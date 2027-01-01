(* Real-Nix scenarios keep their logs, reports, and isolated stores on
   failure. *)
open Test_support

let read_json = Json.from_file

let write_json path value =
  mkdir (Filename.dirname path);
  write path (Json.pretty_to_string value ^ "\n")

let read_lines path = In_channel.with_open_bin path In_channel.input_lines
let events path = List.map (fun l -> Json.from_string l) (read_lines path)
let last xs = List.hd (List.rev xs)
let groups manifest = list "groups" (member "plan" manifest)
let ids groups = List.map (string "id") groups

let counts names =
  let sorted = List.sort_uniq String.compare names in
  `Assoc (List.map (fun name -> name, `Int (count (( = ) name) names)) sorted)

let fresh path =
  mkdir (Filename.dirname path);
  Unix.mkdir path 0o700;
  Unix.realpath path

let temp_dir ?temp_dir prefix =
  let path = Filename.temp_file ?temp_dir prefix "" in
  Sys.remove path;
  fresh path

let file_url path = "file://" ^ path

let cache ?(store = "/nix/store") path =
  let dir = fresh path in
  write
    (dir / "nix-cache-info")
    (sprintf "StoreDir: %s\nWantMassQuery: 1\nPriority: 40\n" store);
  dir

let nix_env ~sandbox extra vars =
  let unset k =
    String.starts_with ~prefix:"NIX_" k
    || String.starts_with ~prefix:"GITHUB_" k
  in
  let config =
    [ "experimental-features = nix-command flakes"
    ; "sandbox = " ^ string_of_bool sandbox
    ; "build-users-group ="
    ; "builders ="
    ; "substituters ="
    ; "extra-substituters ="
    ; "require-sigs = false"
    ; "narinfo-cache-negative-ttl = 0"
    ; "narinfo-cache-positive-ttl = 0"
    ; "max-jobs = 1"
    ; "cores = 1"
    ]
  in
  environment
    ~unset
    (("NO_COLOR", "1")
    :: ("NIX_CONFIG", String.concat "\n" (config @ extra @ [ "" ]))
    :: vars)

type commands =
  { logs : string
  ; lock : Mutex.t
  ; mutable index : Json.t list
  ; mutable next : int
  ; deadline : float option
  }

let now () = Mtime.Span.to_float_ns (Mtime_clock.elapsed ()) /. 1e9

let commands ?deadline dir =
  { logs = fresh (dir / "commands")
  ; lock = Mutex.create ()
  ; index = []
  ; next = 0
  ; deadline
  }

let command
      ?(timeout = 120.)
      ?(during = ignore)
      ?(allow_failure = false)
      log
      env
      label
      args
  =
  let timeout =
    match log.deadline with
    | None -> timeout
    | Some limit -> min timeout (limit -. now ())
  in
  check (timeout > 0.) "Benchmark exceeded its total time budget";
  let prefix =
    Mutex.protect log.lock (fun () ->
      log.next <- log.next + 1;
      log.logs / sprintf "%03d-%s" log.next label)
  in
  let stdout = prefix ^ ".stdout"
  and stderr = prefix ^ ".stderr" in
  Printf.printf "[%s] %s\n%!" label (List.hd args);
  let started = Unix.gettimeofday () in
  let status =
    with_process ~timeout ~during (fun () ->
      exec_logged ~env ~log:stdout ~stderr args)
  in
  let finished = Unix.gettimeofday () in
  let code =
    match status with
    | WEXITED n -> n
    | WSIGNALED s | WSTOPPED s ->
      fail "%s terminated by signal %d, see %s" label s stderr
  in
  let record =
    `Assoc
      [ "label", str label
      ; "command", strings args
      ; "status", `Int code
      ; "exitCode", `Int code
      ; "startedAt", `Float started
      ; "finishedAt", `Float finished
      ; "seconds", `Float (finished -. started)
      ; "durationSeconds", `Float (finished -. started)
      ; "stdout", str (Filename.basename stdout)
      ; "stderr", str (Filename.basename stderr)
      ]
  in
  Mutex.protect log.lock (fun () ->
    log.index <- record :: log.index;
    write_json (log.logs / "index.json") (`List (List.rev log.index)));
  let output = read stdout in
  if (not allow_failure) && code <> 0
  then
    fail "%s exited %d, see %s\n%s\n%s" label code prefix output (read stderr);
  output, record

let write_sets ?system ?(runner = "local-real-nix-fixture") file source sets =
  let runners =
    match system with
    | None -> []
    | Some s -> [ "runners", `Assoc [ s, str runner ] ]
  in
  let entry (id, attr) =
    `Assoc [ "id", str id; "flake", str ("path:" ^ source ^ "#" ^ attr) ]
  in
  write_json file (`Assoc (("sets", `List (List.map entry sets)) :: runners))

let script path content =
  write path ("#!/bin/sh\n" ^ content);
  Unix.chmod path 0o755

let find_tool name =
  match
    String.split_on_char ':' (Sys.getenv "PATH")
    |> List.map (fun dir -> dir / name)
    |> List.find_opt Sys.file_exists
  with
  | Some path -> Unix.realpath path
  | None -> fail "Missing %s, run inside nix develop" name

type t =
  { dir : string
  ; cli : string
  ; log : commands
  ; store : string
  ; cache : string
  ; url : string
  ; plan : string
  ; source : string
  ; ledger : string
  ; evaluator : string
  ; guard : string
  }

let main scenario =
  let cli = ref ""
  and dir = ref None in
  Arg.parse
    [ ( "--directory"
      , Arg.String (fun s -> dir := Some s)
      , "New directory for logs and stores" )
    ]
    (fun s ->
       if !cli <> ""
       then raise (Arg.Bad "Expected one executable")
       else cli := s)
    "EXECUTABLE [--directory DIR]";
  check (!cli <> "") "Pass a built nix-ci-build executable";
  let cli = Unix.realpath !cli in
  Unix.access cli [ X_OK ];
  List.iter (fun name -> ignore (find_tool name)) [ "nix"; "nix-store" ];
  let dir =
    match !dir with Some p -> fresh p | None -> temp_dir "nix-ci-shared-"
  in
  Printf.printf "Real Nix integration artifacts: %s\n%!" dir;
  let store = dir / "store" in
  let cache = cache ~store (dir / "cache") in
  let guard = fresh (dir / "worker-bin") in
  let evaluator = dir / "unexpected-worker-evaluations.log" in
  script
    (guard / "nix-eval-jobs")
    (sprintf "echo \"$*\" >> %s\nexit 91\n" (Filename.quote evaluator));
  let f =
    { dir
    ; cli
    ; store
    ; cache
    ; url = file_url cache
    ; guard
    ; evaluator
    ; log = commands dir
    ; plan = dir / "plan"
    ; source = fresh (dir / "fixture")
    ; ledger = dir / "builders.log"
    }
  in
  let result = scenario f in
  write_json
    (dir / "verification.json")
    (`Assoc (("status", str "success") :: result));
  print_endline "Real Nix checks passed"

(* macOS cannot build in a chroot store. Give each worker fresh state at the
   same logical store path so their derivation identities agree. *)
let with_store ?(worker = false) ?wrapper ?(config = []) ?(extra = []) f name fn
  =
  let dir = fresh (f.dir / "workers" / name) in
  check (not (Sys.file_exists f.store)) "Previous store is still active";
  let remote =
    sprintf
      "local?store=%s&state=%s&log=%s"
      f.store
      (dir / "state")
      (dir / "log")
  in
  let path =
    String.concat
      ":"
      (Option.to_list wrapper
      @ (if worker then [ f.guard ] else [])
      @ [ Sys.getenv "PATH" ])
  in
  let env =
    nix_env
      ~sandbox:false
      config
      (("NIX_REMOTE", remote)
      :: ("NIX_STORE_DIR", f.store)
      :: ("PATH", path)
      :: extra)
  in
  Fun.protect
    ~finally:(fun () ->
      if Sys.file_exists f.store then Unix.rename f.store (dir / "store"))
    (fun () ->
       let result = fn env in
       check
         (not (Sys.file_exists f.evaluator))
         "Prepared worker invoked the evaluator";
       result)

let wrapper f name body =
  let dir = fresh (f.dir / name) in
  script
    (dir / "nix")
    (body ^ "\nexec " ^ Filename.quote (find_tool "nix") ^ " \"$@\"\n");
  dir

let builds f = if Sys.file_exists f.ledger then read_lines f.ledger else []

let expected =
  [ "opaque-shared-tool"
  ; "native-private-branch"
  ; "native-consumer"
  ; "cross-private-branch"
  ; "cross-consumer"
  ]

let make_plan ?output f env name sets plan =
  let flags =
    match output with Some path -> [ "--github-output"; path ] | None -> []
  in
  ignore
    (command
       f.log
       env
       name
       ([ f.cli
        ; "--plan-sets"
        ; sets
        ; "--copy-from"
        ; f.url
        ; "--report-dir"
        ; plan
        ; "--jobs"
        ; "1"
        ]
       @ flags));
  read_json (plan / "execution-plan.json")

let fixture () = read "test/shared-plan-fixture/flake.nix"
let fixture_sets = [ "native", "native"; "cross", "cross" ]

let configure_source source ~system ~ledger settings =
  let settings = ("system", system) :: ("ledger", ledger) :: settings in
  write_json
    (source / "settings.json")
    (`Assoc (List.map (fun (k, v) -> k, str v) settings));
  write
    (source / "settings.nix")
    "builtins.fromJSON (builtins.readFile ./settings.json)\n"

let prepare ?(github = false) ?(sets = fixture_sets) ?(settings = []) f flake =
  write (f.source / "flake.nix") flake;
  let github_output = f.dir / "github-output" in
  let extra = if github then [] else [ "GITHUB_OUTPUT", github_output ] in
  with_store ~extra f "planner" (fun env ->
    let system =
      command
        f.log
        env
        "system"
        [ "nix"
        ; "eval"
        ; "--raw"
        ; "--impure"
        ; "--expr"
        ; "builtins.currentSystem"
        ]
      |> fst
      |> String.trim
    in
    configure_source f.source ~system ~ledger:f.ledger settings;
    let file = f.dir / "sets.json" in
    write_sets ?system:(if github then Some system else None) file f.source sets;
    let output = if github then Some github_output else None in
    let manifest = make_plan ?output f env "plan" file f.plan in
    equal_paths (builds f) [];
    if not github
    then (
      check
        (not (Sys.file_exists (f.plan / "matrix-shared.json")))
        "Local plan emitted a matrix";
      check
        (not (Sys.file_exists github_output))
        "Local plan wrote GitHub outputs");
    system, manifest)

let run_args f workers report =
  [ f.cli
  ; "--run-plan"
  ; f.plan
  ; "--workers"
  ; string_of_int workers
  ; "--jobs"
  ; "1"
  ; "--copy-from"
  ; f.url
  ; "--copy-to"
  ; f.url
  ; "--report-dir"
  ; report
  ; "--cache-refresh"
  ; "0"
  ; "--heartbeat"
  ; "0.1"
  ; "--retries"
  ; "0"
  ]

let wait_for ?(timeout = 20.) process label ready =
  until ~timeout label (fun () ->
    if ready ()
    then Some ()
    else if poll process <> None
    then fail "Process exited before %s" label
    else None)
