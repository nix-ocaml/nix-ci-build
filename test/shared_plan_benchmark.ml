(* Real Linux chroot stores. The ordinary store is only used to evaluate and
   read recipes. Workers can build exactly two roots and one shared input. *)
open Test_support
open Shared_fixture
open Benchmark_guard

type scenario =
  | Fmt_astring
  | Musl_lwt

type benchmark =
  { dir : string
  ; cli : string
  ; log : commands
  ; workers : string
  ; seed : string
  ; caches : string list
  ; max_seed : int
  ; roots : string list
  ; shared : string
  ; scenario : scenario
  ; mutable summary : (string * Json.t) list
  }

let env =
  nix_env ~sandbox:true [ "connect-timeout = 15"; "download-attempts = 2" ]

let run ?(extra = []) ?allow_failure b =
  command ?allow_failure ~timeout:900. b.log (env extra)

let json ?extra b label args =
  run ?extra b label args |> fst |> Json.from_string

let elapsed start = `Float (now () -. start)
let duration = member "durationSeconds"
let note b fields = b.summary <- fields @ b.summary
let keys obj = List.map fst (J.to_assoc obj) |> Paths.of_list

let entries dir =
  Array.to_list (Sys.readdir dir) |> List.map (Filename.concat dir)

let rec bytes path =
  if Sys.is_directory path
  then List.fold_left (fun n p -> n + bytes p) 0 (entries path)
  else (Unix.stat path).st_size

let cache_paths dir =
  let field name lines =
    let prefix = name ^ ": " in
    List.find_map
      (fun s ->
         let n = String.length prefix in
         if String.starts_with ~prefix s
         then Some (String.sub s n (String.length s - n))
         else None)
      lines
  in
  let collect file =
    if not (String.ends_with ~suffix:".narinfo" file)
    then None
    else
      let lines = read_lines file in
      match field "URL" lines with
      | Some archive when Sys.file_exists (dir / archive) ->
        field "StorePath" lines
      | _ -> None
  in
  entries dir |> List.filter_map collect |> Paths.of_list

let infos = function
  | `List items ->
    List.filter_map
      (function `Null -> None | info -> Some (string "path" info, info))
      items
  | obj -> J.to_assoc obj

let reference b = function
  | None ->
    let lock = read_json "flake.lock" in
    let nodes = member "nodes" lock in
    let input =
      member (string "root" lock) nodes |> member "inputs" |> string "nixpkgs"
    in
    let source = member input nodes |> member "locked" in
    expect source "type" (str "github");
    expect source "owner" (str "nix-ocaml");
    expect source "repo" (str "nix-overlays");
    "github:nix-ocaml/nix-overlays/" ^ string "rev" source, source
  | Some ref_ ->
    let source =
      json b "lock-source" [ "nix"; "flake"; "metadata"; "--json"; ref_ ]
      |> member "locked"
    in
    (* getFlake requires a content hash for pure evaluation of a path. *)
    let suffix =
      if String.starts_with ~prefix:"path:" ref_
      then
        let hash =
          string "narHash" source
          |> String.to_seq
          |> Seq.map (function
            | '+' -> "%2B"
            | '/' -> "%2F"
            | '=' -> "%3D"
            | c -> String.make 1 c)
          |> List.of_seq
          |> String.concat ""
        in
        "?narHash=" ^ hash
      else ""
    in
    ref_ ^ suffix, source

let packages = function
  | Fmt_astring ->
    {|let p = f.legacyPackages.x86_64-linux.ocaml-ng.ocamlPackages_5_5;
       in { inherit (p) fmt astring topkg; }|}
  | Musl_lwt ->
    {|let
       p = f.legacyPackages.x86_64-linux.pkgsCross.musl64.ocaml-ng;
       first = p.ocamlPackages_5_5.lwt;
       helpers = builtins.filter (d: (d.pname or "") == "libev") first.propagatedBuildInputs;
     in { musl_5_5 = first; musl_5_6 = p.ocamlPackages_5_6.lwt;
          libev = assert builtins.length helpers == 1; builtins.head helpers; }|}

type resolved =
  { graph : Plan.t
  ; packages : Json.t
  ; withheld : Paths.t
  ; outputs : Paths.t
  ; boundary : Paths.t
  }

let drv packages name = string "drvPath" (member name packages)

let resolve b ref_ =
  let started = now () in
  let reference, source = reference b ref_ in
  let scope =
    sprintf
      "let f = builtins.getFlake %s; p = %s; in "
      (Json.to_string (str reference))
      (packages b.scenario)
  in
  let expr =
    scope
    ^ {|builtins.mapAttrs (_: d: {
    inherit (d) name system drvPath outputs;
    outputPaths = builtins.listToAttrs (map
      (output: { name = output; value = (builtins.getAttr output d).outPath; }) d.outputs);
  }) p|}
  in
  let packages =
    json b "resolve-packages" [ "nix"; "eval"; "--json"; "--expr"; expr ]
  in
  let roots = List.map (drv packages) b.roots
  and shared = drv packages b.shared in
  let withheld = Paths.of_list (shared :: roots) in
  let outputs =
    J.to_assoc packages
    |> List.concat_map (fun (_, p) ->
      member "outputPaths" p
      |> J.to_assoc
      |> List.map (fun (_, v) -> J.to_string v))
    |> Paths.of_list
  in
  let graph =
    json
      b
      "read-recipes"
      ([ "nix"; "derivation"; "show"; "--recursive" ] @ roots)
    |> decode
  in
  List.iter
    (fun path ->
       if
         not
           (List.exists
              (fun (e : Plan.edge) -> e.drv_path = shared)
              (node graph path).inputs)
       then fail "%s no longer directly consumes %s" path shared)
    roots;
  let boundary = boundary graph withheld in
  check
    (Paths.cardinal withheld = 3 && Paths.cardinal boundary <= 32)
    "Fixture exceeds its three-derivation budget";
  let source_dir = fresh (b.dir / "packages") in
  let attrs =
    List.map (fun name -> sprintf "%s.package = p.%s;" name name) b.roots
  in
  write
    (source_dir / "flake.nix")
    (sprintf "{ outputs = _: %s { %s }; }\n" scope (String.concat " " attrs));
  note
    b
    [ "nixOverlays", source
    ; "packages", packages
    ; "boundaryPaths", strings (Paths.elements boundary)
    ; "resolutionSeconds", elapsed started
    ];
  write_json (b.dir / "packages.json") packages;
  { graph; packages; withheld; outputs; boundary }

let succeeded record = member "exitCode" record = `Int 0
let indexed = List.mapi (fun i v -> i, v)

let seed_cache b r =
  let started = now () in
  let probe path (index, cache) =
    let output, record =
      run
        ~allow_failure:true
        b
        (sprintf "probe-seed-%d" index)
        [ "nix"; "path-info"; "--store"; cache; "--recursive"; "--json"; path ]
    in
    if not (succeeded record)
    then None
    else
      let entries = infos (Json.from_string output) in
      if
        List.mem_assoc path entries
        && List.for_all (fun (_, info) -> info <> `Null) entries
      then Some entries
      else None
  in
  (* Measure the distinct closure before transferring any archives. *)
  let closure = Hashtbl.create 100 in
  let caches = indexed b.caches in
  Paths.iter
    (fun path ->
       match List.find_map (probe path) caches with
       | None -> fail "No complete cached closure for boundary %s" path
       | Some entries ->
         List.iter
           (fun (path, info) -> Hashtbl.replace closure path info)
           entries)
    r.boundary;
  let nar_bytes =
    Hashtbl.fold
      (fun _ info total ->
         let n = J.to_int (member "narSize" info) in
         check
           (n >= 0 && n <= b.max_seed - total)
           "Seed closure exceeds byte budget";
         total + n)
      closure
      0
  in
  let closure =
    `Assoc (Hashtbl.to_seq closure |> List.of_seq |> List.sort compare)
  in
  let paths = keys closure in
  check
    (Paths.disjoint paths r.outputs)
    "Seed closure contains withheld outputs";
  write_json (b.dir / "seed-closure.json") closure;
  (* Base paths often exist in both caches. Prefer the fallback first and retry
     missing archives from the other provider, without invoking builds. *)
  let errors = ref [] in
  let transfer attempt (i, cache) =
    let missing = Paths.diff paths (cache_paths b.seed) in
    if not (Paths.is_empty missing)
    then
      let output, record =
        run
          ~allow_failure:true
          b
          (sprintf "probe-transfer-%d-%d" attempt i)
          ([ "nix-store"
           ; "--check-validity"
           ; "--print-invalid"
           ; "--store"
           ; cache
           ]
          @ Paths.elements missing)
      in
      if succeeded record
      then (
        let invalid =
          lines output |> List.filter (( <> ) "") |> Paths.of_list
        in
        check (Paths.subset invalid missing) "Unexpected validity probe result";
        let copy = Paths.diff missing invalid in
        if not (Paths.is_empty copy)
        then
          let _, record =
            run
              ~allow_failure:true
              b
              (sprintf "copy-seed-%d-%d" attempt i)
              ([ "nix"
               ; "copy"
               ; "--from"
               ; cache
               ; "--to"
               ; file_url b.seed ^ "?compression=zstd"
               ]
              @ Paths.elements copy)
          in
          if not (succeeded record)
          then errors := string "stderr" record :: !errors)
  in
  for attempt = 0 to 1 do
    List.iter (transfer attempt) (List.rev caches)
  done;
  let seeded = cache_paths b.seed in
  if not (Paths.subset paths seeded)
  then
    fail
      "Missing cached archives: %s"
      (String.concat ", " (Paths.elements (Paths.diff paths seeded)));
  check (Paths.disjoint seeded r.outputs) "Seed cache contains withheld output";
  note
    b
    [ ( "seed"
      , `Assoc
          [ "durationSeconds", elapsed started
          ; "paths", `Int (Paths.cardinal seeded)
          ; "narBytes", `Int nar_bytes
          ; "fileBytes", `Int (bytes b.seed)
          ; "maxNarBytes", `Int b.max_seed
          ; "transferErrorLogs", strings (List.rev !errors)
          ] )
    ];
  seeded

type plan =
  { name : string
  ; directory : string
  ; groups : Json.t list
  ; planning : float
  }

let plan b r name names =
  let directory = b.dir / "plans" / name in
  let sets = b.dir / (name ^ "-sets.json") in
  write_sets sets (b.dir / "packages") (List.map (fun id -> id, id) names);
  let _, record =
    run
      b
      ("plan-" ^ name)
      [ b.cli
      ; "--plan-sets"
      ; sets
      ; "--copy-from"
      ; file_url b.seed
      ; "--report-dir"
      ; directory
      ]
  in
  let manifest = read_json (directory / "execution-plan.json") in
  let groups = groups manifest in
  let roots = List.map (drv r.packages) names
  and shared = drv r.packages b.shared in
  equal_paths (List.concat_map (values "members") groups) (shared :: roots);
  let requests = list "requests" (member "plan" manifest) in
  equal_paths
    (List.concat_map (list "roots") requests
    |> List.map (string "drvPath")
    |> List.sort_uniq String.compare)
    roots;
  (match names, List.filter (kind "shared") groups with
  | [ _ ], [] when List.length groups = 1 -> ()
  | [ _; _ ], [ producer ] when List.length groups = 3 ->
    expect producer "members" (strings [ shared ])
  | _ -> failwith "Unexpected ownership shape");
  { name; directory; groups; planning = number "durationSeconds" record }

let execute b r seeded (plan, group, cache) =
  let id = string "id" group in
  let name = plan.name ^ "-" ^ id in
  let store = b.workers / name in
  check (not (Sys.file_exists store)) "Worker store must start empty";
  let tmp = fresh (b.workers / "build-tmp" / name) in
  let extra =
    [ "NIX_REMOTE", store
    ; "TMPDIR", tmp
    ; "NIX_CI_BUILD_RUN_ID", plan.name
    ; "NIX_CI_BUILD_ATTEMPT_ID", "1"
    ]
  in
  let relative = "reports" / plan.name / id in
  let report = fresh (b.dir / relative) in
  let started = Unix.gettimeofday () in
  let bootstrap status fields =
    let finished = Unix.gettimeofday () in
    let data =
      `Assoc
        (fields
        @ [ "groupId", str id
          ; "runId", str plan.name
          ; "attemptId", str "1"
          ; "startedAt", `Float started
          ; "operation", str "verify-bounded-work"
          ; "status", str status
          ; "workerStore", str store
          ; "buildTemporaryDirectory", str tmp
          ; "finishedAt", `Float finished
          ; "durationSeconds", `Float (finished -. started)
          ])
    in
    write_json (report / "bootstrap.json") data;
    duration data
  in
  let preflight =
    try
      (* Import only recipes and sources so worker traces include dependency
         downloads. *)
      let roots = list "roots" group in
      ignore
        (run
           ~extra
           b
           ("recipes-" ^ name)
           ([ "nix"
            ; "copy"
            ; "--derivation"
            ; "--from"
            ; file_url (plan.directory / "store")
            ]
           @ List.map (string "drvPath") roots));
      let local =
        json
          ~extra
          b
          ("local-paths-" ^ name)
          [ "nix"; "path-info"; "--all"; "--json" ]
        |> infos
        |> List.map fst
        |> Paths.of_list
      in
      check
        (Paths.disjoint local r.outputs)
        "Fresh worker already contains benchmark output";
      let available =
        Paths.union seeded (Paths.union (cache_paths cache) local)
      in
      let edges =
        List.map
          (fun root ->
             Plan.
               { drv_path = string "drvPath" root
               ; outputs = values "outputs" root
               })
          roots
      in
      let missing = missing r.graph edges available in
      equal_paths (Paths.elements missing) (values "members" group);
      check
        (Paths.subset missing r.withheld)
        "Worker preflight rejects unexpected builds";
      check
        (Paths.subset (Paths.of_list (values "requiredPaths" group)) available)
        "Unpublished prerequisite";
      bootstrap
        "success"
        [ "missingDerivations", strings (Paths.elements missing) ]
    with
    | exn ->
      ignore (bootstrap "failed" [ "error", str (Printexc.to_string exn) ]);
      raise exn
  in
  let _, timing =
    run
      ~extra
      b
      ("execute-" ^ name)
      [ b.cli
      ; "--execute-plan"
      ; plan.directory
      ; "--group"
      ; id
      ; "--copy-from"
      ; file_url b.seed
      ; "--copy-from"
      ; file_url cache
      ; "--copy-to"
      ; file_url cache ^ "?compression=zstd"
      ; "--report-dir"
      ; report
      ; "--jobs"
      ; "1"
      ; "--cache-refresh"
      ; "0"
      ; "--retries"
      ; "0"
      ]
  in
  let results = read_json (report / "results.json") in
  expect (read_json (report / "execution.json")) "status" (str "success");
  expect results "status" (str "success");
  let builds =
    list "derivations" results
    |> List.filter (fun row ->
      status "built" row
      && member "buildSeconds" row <> `Null
      && number "buildSeconds" row > 0.)
  in
  equal_paths (List.map (string "drvPath") builds) (values "members" group);
  let phases =
    events (report / "execution-events.jsonl")
    |> List.filter (event "phase_finish")
    |> List.map (fun e -> string "phase" e, duration e)
  in
  let compact row =
    `Assoc
      (List.map
         (fun k -> k, member k row)
         [ "drvPath"; "name"; "buildSeconds" ])
  in
  `Assoc
    [ "groupId", str id
    ; "preflightSeconds", preflight
    ; "executionSeconds", duration timing
    ; "phases", `Assoc phases
    ; "builds", `List (List.map compact builds)
    ; "report", str relative
    ]

(* Join both workers even if one fails, before publishing the final evidence. *)
let parallel fn tasks =
  let start task =
    let result = ref None in
    let thread =
      Thread.create
        (fun () -> result := Some (try Ok (fn task) with exn -> Error exn))
        ()
    in
    thread, result
  in
  let jobs = List.map start tasks in
  List.iter (fun (thread, _) -> Thread.join thread) jobs;
  List.map
    (fun (_, result) ->
       match !result with
       | Some (Ok v) -> v
       | Some (Error exn) -> raise exn
       | None -> failwith "Lost worker")
    jobs

let compare_runs b ref_ =
  let r = resolve b ref_ in
  let seeded = seed_cache b r in
  let independent = List.map (fun name -> plan b r name [ name ]) b.roots in
  let coordinated = plan b r "coordinated" b.roots in
  let output plan = cache (b.dir / "output-caches" / plan.name) in
  let separate = List.map output independent
  and shared = output coordinated in
  let worker = execute b r seeded in
  let measure name plans caches work =
    let start = now () in
    let workers = work () in
    let wall = elapsed start in
    let builds = List.concat_map (list "builds") workers in
    let observed = List.map (string "drvPath") builds in
    let expected = b.roots @ List.map (fun _ -> b.shared) plans in
    equal_paths observed (List.map (drv r.packages) expected);
    note
      b
      [ ( name
        , `Assoc
            [ "workers", `List workers
            ; "observedBuildCounts", counts observed
            ; "buildCount", `Int (List.length builds)
            ; "wallSeconds", wall
            ; ( "planningSeconds"
              , `Float (List.fold_left (fun n p -> n +. p.planning) 0. plans) )
            ; ( "buildSeconds"
              , `Float
                  (List.fold_left
                     (fun n job -> n +. number "buildSeconds" job)
                     0.
                     builds) )
            ; ( "outputCacheFileBytes"
              , `Int (List.fold_left (fun n dir -> n + bytes dir) 0 caches) )
            ] )
      ]
  in
  (* Create shared parents before starting the concurrent preflights. *)
  mkdir (b.workers / "build-tmp");
  List.iter
    (fun p -> mkdir (b.dir / "reports" / p.name))
    (coordinated :: independent);
  measure "independent" independent separate (fun () ->
    parallel
      worker
      (List.map2 (fun p cache -> p, one p.groups, cache) independent separate));
  measure "coordinated" [ coordinated ] [ shared ] (fun () ->
    let producer = List.find (kind "shared") coordinated.groups in
    let result = worker (coordinated, producer, shared) in
    let consumers = List.filter (kind "package") coordinated.groups in
    result
    :: parallel worker (List.map (fun g -> coordinated, g, shared) consumers));
  List.iter
    (fun plan ->
       ignore
         (run
            b
            ("aggregate-" ^ plan.name)
            [ b.cli
            ; "--aggregate-plan"
            ; plan.directory
            ; "--reports"
            ; b.dir / "reports" / plan.name
            ; "--report-dir"
            ; b.dir / "aggregate" / plan.name
            ]))
    (independent @ [ coordinated ])

let finish b error =
  let status = if Option.is_some error then "failed" else "success" in
  note b [ "finishedAt", `Float (Unix.gettimeofday ()); "status", str status ];
  Option.iter (fun message -> note b [ "error", str message ]) error;
  write_json (b.dir / "benchmark.json") (`Assoc b.summary);
  let buf = Buffer.create 1024 in
  let line fmt = Printf.bprintf buf (fmt ^^ "\n") in
  line "# Shared dependency comparison\n\nStatus: **%s**\n" status;
  Option.iter
    (fun e ->
       line
         "The bounded experiment stopped with `%s`.\n"
         (String.map (function '`' -> '\'' | c -> c) e))
    error;
  if List.mem_assoc "coordinated" b.summary
  then (
    line
      "%s\n"
      (match b.scenario with
      | Musl_lwt ->
        "Two musl Lwt builds for OCaml 5.5 and 5.6 share libev from the pinned \
         nix-overlays source."
      | Fmt_astring -> "The locked fmt and astring packages share topkg.");
    line "| Observed metric | Independent stores | Coordinated stores |";
    line "| --- | ---: | ---: |";
    List.iter
      (fun (label, key, unit) ->
         let value name =
           sprintf "%.2f%s" (number key (List.assoc name b.summary)) unit
         in
         line
           "| %s | %s | %s |"
           label
           (value "independent")
           (value "coordinated"))
      [ "Derivations built", "buildCount", ""
      ; "Build activity", "buildSeconds", " s"
      ; "Worker wall time", "wallSeconds", " s"
      ; "Planning", "planningSeconds", " s"
      ; "Published cache files", "outputCacheFileBytes", " bytes"
      ];
    line
      "\n\
       Build activity sums elapsed Nix build time. Each case runs up to two \
       single-core workers on one machine. The coordinated workers wait for \
       their prerequisite, which can increase wall time for small jobs. Seed \
       and bootstrap timings are separate. Cache file sizes measure disk \
       usage.";
    line
      "\n\
       See the attached reports for worker traces, exact derivations and \
       preflight checks.");
  write (b.dir / "summary.md") (Buffer.contents buf)

let () =
  let cli = ref ""
  and dir = ref ""
  and caches = ref []
  and musl = ref false in
  let max_seed = 2 * 1024 * 1024 * 1024 in
  let max_bytes = ref max_seed
  and ref_ = ref None
  and deadline = ref None in
  let test = ref false in
  Arg.parse
    [ "--self-test", Arg.Set test, "Run bounded-work guard checks without Nix"
    ; "--directory", Arg.Set_string dir, "New directory for logs and reports"
    ; ( "--copy-from"
      , Arg.String (fun s -> caches := s :: !caches)
      , "Read cache, repeatable" )
    ; ( "--scenario"
      , Arg.Symbol
          ([ "fmt-astring"; "musl-lwt" ], fun s -> musl := s = "musl-lwt")
      , "Package selection" )
    ; ( "--max-seed-bytes"
      , Arg.Set_int max_bytes
      , "Maximum uncompressed cache size" )
    ; ( "--nix-overlays-ref"
      , Arg.String (fun s -> ref_ := Some s)
      , "Pinned GitHub or store reference" )
    ; ( "--deadline-seconds"
      , Arg.Float (fun f -> deadline := Some f)
      , "Total time budget" )
    ]
    (fun s ->
       if !cli <> ""
       then raise (Arg.Bad "Expected one executable")
       else cli := s)
    "EXECUTABLE --directory DIR [OPTIONS]";
  if !test
  then (
    self_test ();
    exit 0);
  check
    (Sys.file_exists "/proc/sys/kernel/ostype"
    && String.trim (read "/proc/sys/kernel/ostype") = "Linux")
    "Real package builds require Linux chroot stores";
  check (!cli <> "" && !dir <> "") "Pass a built executable and --directory";
  let cli = Unix.realpath !cli in
  Unix.access cli [ X_OK ];
  Option.iter
    (fun s ->
       check (immutable_reference s) "Expected immutable nix-overlays reference")
    !ref_;
  Option.iter
    (fun f -> check (Float.is_finite f && f > 0.) "Deadline must be positive")
    !deadline;
  check (!max_bytes >= 0) "Byte limit must be nonnegative";
  let scenario, roots, shared, name =
    if !musl
    then (
      check (Option.is_some !ref_) "musl-lwt requires --nix-overlays-ref";
      check (!max_bytes <= max_seed) "musl-lwt has a 2 GiB seed ceiling";
      deadline := Some (min 1200. (Option.value !deadline ~default:1200.));
      Musl_lwt, [ "musl_5_5"; "musl_5_6" ], "libev", "musl-lwt")
    else Fmt_astring, [ "fmt"; "astring" ], "topkg", "fmt-astring"
  in
  let dir = fresh !dir in
  let log =
    commands ?deadline:(Option.map (fun s -> now () +. s) !deadline) dir
  in
  (* A sandboxed Linux worker cannot traverse the runner's private home. *)
  let workers = temp_dir ~temp_dir:"/tmp" "nix-ci-benchmark-workers-" in
  Printf.printf "Retained worker stores: %s\n%!" workers;
  let caches =
    match !caches with
    | [] ->
      [ "https://anmonteiro.nix-cache.workers.dev"; "https://cache.nixos.org" ]
    | xs -> List.rev xs
  in
  let summary =
    [ "version", `Int 1
    ; "startedAt", `Float (Unix.gettimeofday ())
    ; "scenario", str name
    ; "workerStoreDirectory", str workers
    ; ( "deadlineSeconds"
      , match !deadline with None -> `Null | Some n -> `Float n )
    ]
  in
  let b =
    { dir
    ; cli
    ; log
    ; workers
    ; seed = cache (dir / "seed-cache")
    ; caches
    ; max_seed = !max_bytes
    ; scenario
    ; roots
    ; shared
    ; summary
    }
  in
  match compare_runs b !ref_ with
  | () -> finish b None
  | exception exn ->
    finish b (Some (Printexc.to_string exn));
    raise exn
