(* Cross-runner plans carry derivations, not evaluator-local availability.
   Workers import their boundary outputs before giving owned work to Nix. *)
let fail message = failwith message
let strings = Json.strs
let unique xs = List.sort_uniq xs ~cmp:String.compare
let unwrap = function Ok value -> value | Error message -> fail message

let required_string context = function
  | `String value when value <> "" -> value
  | _ -> fail (context ^ ": expected a nonempty string")

let fields context = function
  | `Assoc fields -> fields
  | _ -> fail (context ^ ": expected an object")

let array context = function
  | `List values -> values
  | _ -> fail (context ^ ": expected an array")

let write_text path text =
  let channel = open_out_bin path in
  Fun.protect
    ~finally:(fun () -> close_out_noerr channel)
    (fun () -> output_string channel text)

let absolute path =
  if Filename.is_relative path
  then Filename.concat (Sys.getcwd ()) path
  else path

let with_roots f =
  let directory = Filename.temp_file "nix-ci-shared-roots-" "" in
  Unix.unlink directory;
  Unix.mkdir directory 0o700;
  let rec remove path =
    match (Unix.lstat path).st_kind with
    | Unix.S_DIR ->
      Array.iter (Sys.readdir path) ~f:(fun name ->
        remove (Filename.concat path name));
      Unix.rmdir path
    | _ -> Unix.unlink path
  in
  Fun.protect
    ~finally:(fun () -> try remove directory with Unix.Unix_error _ -> ())
    (fun () -> f directory)

let graph_json graph =
  `Assoc
    (List.map (Plan.nodes graph) ~f:(fun (node : Plan.node) ->
       ( node.drv_path
       , `Assoc
           [ "name", `String node.name
           ; "system", `String node.system
           ; ( "env"
             , `Assoc
                 [ ( "allowSubstitutes"
                   , `String (if node.allow_substitutes then "1" else "") )
                 ] )
           ; ( "outputs"
             , `Assoc
                 (List.map node.outputs ~f:(fun (name, path) ->
                    name, Json.optional Json.str path)) )
           ; ( "inputDrvs"
             , `Assoc
                 (List.map node.inputs ~f:(fun (edge : Plan.edge) ->
                    edge.drv_path, strings edge.outputs)) )
           ] )))

let selected graph (edge : Plan.edge) =
  let node =
    match Plan.find graph edge.drv_path with
    | Some node -> node
    | None -> fail ("Missing derivation " ^ edge.drv_path)
  in
  List.filter_map node.outputs ~f:(fun (name, path) ->
    if List.mem "*" ~set:edge.outputs || List.mem name ~set:edge.outputs
    then
      match path with
      | Some path -> Some path
      | None -> fail ("Unresolved output " ^ edge.drv_path ^ "^" ^ name)
    else None)

let probe process_mgr ~log_dir stores paths =
  let available = Hashtbl.create (List.length paths) in
  List.iter stores ~f:(fun store ->
    let paths =
      List.filter paths ~f:(fun path -> not (Hashtbl.mem available path))
    in
    let infos, warning =
      Backend.path_info process_mgr ~log_dir ~store ~fresh:true paths
    in
    Option.iter (fun message -> fail message) warning;
    List.iter infos ~f:(fun (path, info) ->
      Hashtbl.replace available path (Plan.Cached info)));
  available

let availability table path =
  Option.value (Hashtbl.find_opt table path) ~default:Plan.Missing

let remote_graph_availability
      process_mgr
      ~log_dir
      ~available
      ~checked
      graph
      stores
      roots
  =
  let visited = Hashtbl.create 1024 in
  let rec walk edges =
    let edges =
      List.filter edges ~f:(fun edge ->
        if Hashtbl.mem visited edge
        then false
        else (
          Hashtbl.add visited edge ();
          true))
    in
    if edges <> []
    then (
      let paths =
        unique (List.concat_map edges ~f:(selected graph))
        |> List.filter ~f:(fun path -> not (Hashtbl.mem checked path))
      in
      if paths <> []
      then
        Printf.printf
          "Checking %d dependency outputs in shared caches\n%!"
          (List.length paths);
      let found = probe process_mgr ~log_dir stores paths in
      Hashtbl.iter (Hashtbl.replace available) found;
      List.iter paths ~f:(fun path -> Hashtbl.replace checked path ());
      let next =
        List.concat_map edges ~f:(fun (edge : Plan.edge) ->
          let node = Option.get (Plan.find graph edge.drv_path) in
          let paths = selected graph edge in
          if
            node.allow_substitutes
            && paths <> []
            && List.for_all paths ~f:(Hashtbl.mem available)
          then []
          else node.inputs)
      in
      walk next)
  in
  walk roots;
  available

let require_success description result =
  if not (Backend.successful result)
  then fail (description ^ ": " ^ Backend.error result)

let store_copy process_mgr ~log ~source ~destination drvs =
  let args =
    [ "copy"; "--derivation"; "--stdin" ]
    @ (match source with None -> [] | Some store -> [ "--from"; store ])
    @ match destination with None -> [] | Some store -> [ "--to"; store ]
  in
  let result =
    Backend.run
      process_mgr
      ~capture:false
      ~log_path:log
      ~input:(String.concat ~sep:"\n" drvs ^ "\n")
      (Backend.nix args)
  in
  require_success "Cannot transfer derivation closure" result

let append_outputs path values =
  let channel =
    open_out_gen
      [ Open_wronly; Open_creat; Open_append; Open_binary ]
      0o600
      path
  in
  Fun.protect
    ~finally:(fun () -> close_out_noerr channel)
    (fun () ->
       List.iter values ~f:(fun (name, value) ->
         Printf.fprintf channel "%s=%s\n" name value))

let plan ~sets_file ~directory ~jobs ~copy_from ~github_output env =
  let process_mgr = Eio.Stdenv.process_mgr env in
  Json.mkdir directory;
  let logs = Filename.concat directory "logs" in
  Json.mkdir logs;
  let config = Json.read sets_file in
  let sets = array "sets" (Json.member "sets" config) in
  let runners =
    match Json.member "runners" config with
    | `Null -> []
    | value -> fields "runners" value
  in
  let github_output =
    match github_output with
    | None when runners <> [] -> Sys.getenv_opt "GITHUB_OUTPUT"
    | value -> value
  in
  let github = runners <> [] || github_output <> None in
  List.iter runners ~f:(fun (_, value) ->
    match value with
    | `String value when value <> "" -> ()
    | `List labels when labels <> [] ->
      List.iter labels ~f:(fun value ->
        ignore (required_string "runner label" value))
    | _ -> fail "Runner must be a label or a nonempty array of labels");
  let stores =
    if copy_from = [] then Backend.substituters process_mgr else copy_from
  in
  with_roots (fun gc_dir ->
    let errors = ref []
    and records = ref []
    and shallow = ref Plan.empty in
    let selections =
      List.map sets ~f:(fun set ->
        let id = required_string "set.id" (Json.member "id" set) in
        let flake = required_string "set.flake" (Json.member "flake" set) in
        Printf.printf "Evaluating %s (%s)\n%!" id flake;
        Shared_eval.selection id flake)
    in
    let help = (Backend.run process_mgr [ "nix-eval-jobs"; "--help" ]).stdout in
    let supports sub = Json.contains ~sub help in
    let parallel, workers, batches =
      Shared_eval.schedule ~supports ~jobs selections
    in
    let memory_args =
      if List.length selections > 1 && supports "--max-memory-size"
      then [ "--max-memory-size"; "1536" ]
      else []
    in
    let hints = Hashtbl.create 1024 in
    let cache_args =
      if
        supports "--shallow-cache-status"
        && stores <> []
        && Shared_eval.same_caches stores (Backend.substituters process_mgr)
      then
        [ "--check-cache-status"
        ; "--shallow-cache-status"
        ; "--option"
        ; "substituters"
        ; String.concat ~sep:" " stores
        ; "--option"
        ; "narinfo-cache-negative-ttl"
        ; "0"
        ]
      else []
    in
    Printf.printf
      "Planning package sets · batches %d · concurrency %d · workers per batch \
       %d · %s cache checks\n\
       %!"
      (List.length batches)
      parallel
      workers
      (if cache_args = [] then "direct" else "batched");
    List.mapi batches ~f:(fun i x -> i, x)
    |> Eio.Fiber.List.iter ~max_fibers:parallel (fun (index, (batch, args)) ->
      let resolve = Shared_eval.resolver batch in
      let label =
        String.concat
          ~sep:", "
          (List.map batch ~f:(fun (s : Shared_eval.selection) -> s.id))
      in
      let on_error message =
        errors :=
          `Assoc [ "set", `String label; "error", `String message ] :: !errors
      in
      let on_stdout line =
        try
          let record = Yojson.Safe.from_string line in
          let set, attr = resolve (Json.string (Json.member "attr" record)) in
          let id = set.id
          and flake = set.flake in
          if Json.member "error" record <> `Null
          then
            errors :=
              `Assoc
                [ "set", `String id
                ; "attr", `String attr
                ; "error", Json.member "error" record
                ]
              :: !errors
          else
            let drv_path =
              required_string "evaluated drvPath" (Json.member "drvPath" record)
            in
            set.roots <- { Plan.drv_path; outputs = [ "*" ] } :: set.roots;
            if cache_args <> []
            then
              List.iter (Shared_eval.substitutions record) ~f:(fun path ->
                Hashtbl.replace hints path ());
            let node : Plan.node =
              { drv_path
              ; name = Json.string (Json.member "name" record)
              ; system = Json.string (Json.member "system" record)
              ; inputs = []
              ; allow_substitutes = true
              ; outputs =
                  List.map
                    (Json.assoc (Json.member "outputs" record))
                    ~f:(fun (name, value) ->
                      ( name
                      , match value with
                        | `String value -> Some value
                        | _ -> None ))
              }
            in
            shallow := Plan.merge !shallow (Plan.of_nodes [ node ]);
            records :=
              `Assoc
                [ "set", `String id
                ; "flake", `String flake
                ; "attr", `String attr
                ; "drvPath", `String drv_path
                ]
              :: !records
        with
        | exn -> on_error (Printexc.to_string exn)
      in
      let gc_set = Filename.concat gc_dir (string_of_int index) in
      Json.mkdir gc_set;
      let result =
        Backend.run
          process_mgr
          ~capture:false
          ~on_stdout
          ~log_path:
            (Filename.concat logs (Printf.sprintf "evaluation-%d.log" index))
          ([ "nix-eval-jobs"
           ; "--gc-roots-dir"
           ; gc_set
           ; "--force-recurse"
           ; "--workers"
           ; string_of_int workers
           ]
          @ memory_args
          @ cache_args
          @ args)
      in
      if not (Backend.successful result)
      then on_error (Backend.error result)
      else
        Printf.printf
          "Evaluated batch %d (%d roots) · %s\n%!"
          (index + 1)
          (List.fold_left batch ~init:0 ~f:(fun n (s : Shared_eval.selection) ->
             n + List.length s.roots))
          label);
    let requests =
      List.map selections ~f:(fun (set : Shared_eval.selection) ->
        { Shared_plan.id = set.id
        ; roots = List.sort_uniq set.roots ~cmp:Stdlib.compare
        })
    in
    Json.atomic_write
      (Filename.concat directory "evaluation.json")
      (`Assoc
          [ "attributes", `List (List.rev !records)
          ; "errors", `List (List.rev !errors)
          ]);
    if !errors <> []
    then
      fail
        (Printf.sprintf
           "%d evaluation errors; see evaluation.json"
           (List.length !errors));
    let drvs =
      unique
        (List.concat_map requests ~f:(fun (request : Shared_plan.request) ->
           List.map request.roots ~f:(fun (edge : Plan.edge) -> edge.drv_path)))
    in
    let roots =
      List.concat_map requests ~f:(fun (request : Shared_plan.request) ->
        request.roots)
    in
    (* Inspect real root metadata before deciding cache cuts: evaluator records
       do not carry allowSubstitutes. Warm sets need no recursive expansion. *)
    Printf.printf
      "Checking %d unique roots in shared caches\n%!"
      (List.length drvs);
    let root_graph =
      if drvs = []
      then Plan.empty
      else Plan.merge !shallow (Backend.graph process_mgr ~recursive:false drvs)
    in
    let root_paths = unique (List.concat_map roots ~f:(selected root_graph)) in
    let unresolved =
      List.filter root_paths ~f:(fun p -> not (Hashtbl.mem hints p))
    in
    Printf.printf
      "Evaluator confirmed %d of %d outputs in shared caches, checking %d \
       directly\n\
       %!"
      (List.length root_paths - List.length unresolved)
      (List.length root_paths)
      (List.length unresolved);
    let available = probe process_mgr ~log_dir:logs stores unresolved in
    let cached =
      Plan.Cached { references = []; download_size = None; nar_size = None }
    in
    List.iter root_paths ~f:(fun p ->
      if Hashtbl.mem hints p then Hashtbl.replace available p cached);
    let checked = Hashtbl.create (List.length root_paths) in
    List.iter root_paths ~f:(fun path -> Hashtbl.replace checked path ());
    let missing_roots =
      List.filter drvs ~f:(fun drv ->
        let node = Option.get (Plan.find root_graph drv) in
        (not node.allow_substitutes)
        || List.exists node.outputs ~f:(function
          | _, Some path -> not (Hashtbl.mem available path)
          | _, None -> true))
    in
    Printf.printf
      "Expanding %d uncached roots (%d cached)\n%!"
      (List.length missing_roots)
      (List.length drvs - List.length missing_roots);
    let graph =
      if missing_roots = []
      then root_graph
      else Plan.merge root_graph (Backend.graph process_mgr missing_roots)
    in
    let available =
      remote_graph_availability
        process_mgr
        ~log_dir:logs
        ~available
        ~checked
        graph
        stores
        roots
    in
    let planned =
      unwrap
        (Shared_plan.create
           graph
           ~requests
           ~availability:(availability available))
    in
    let shared, packages =
      List.partition planned.groups ~f:(fun (group : Shared_plan.group) ->
        group.kind = `Shared)
    in
    let matrices =
      if github
      then
        Some
          ( Shared_github.matrix ~runners shared
          , Shared_github.matrix ~runners packages )
      else None
    in
    let cached = Hashtbl.to_seq_keys available |> List.of_seq |> unique in
    let manifest =
      `Assoc
        [ "version", `Int 1
        ; "graph", graph_json graph
        ; "plan", Shared_plan.to_yojson planned
        ; "cachedPaths", strings cached
        ; "attributes", `List (List.rev !records)
        ]
    in
    Json.atomic_write (Filename.concat directory "execution-plan.json") manifest;
    Option.iter
      (fun (shared_matrix, package_matrix) ->
         Json.atomic_write
           (Filename.concat directory "matrix-shared.json")
           shared_matrix;
         Json.atomic_write
           (Filename.concat directory "matrix-packages.json")
           package_matrix)
      matrices;
    let group_lines =
      List.map planned.groups ~f:(fun (group : Shared_plan.group) ->
        Printf.sprintf
          "| `%s` | %s | %s | %d | %s |"
          group.id
          (if group.kind = `Shared then "Shared" else "Packages")
          group.system
          (List.length group.members)
          (String.concat ~sep:", " group.consumers))
    in
    let summary =
      Printf.sprintf
        "# Shared dependency plan\n\n\
         %d package sets · %d unique roots · %d shared groups · %d package \
         groups\n\n\
         | Group | Stage | Build system | Owned derivations | Consumers |\n\
         | --- | --- | --- | ---: | --- |\n\
         %s\n"
        (List.length requests)
        (List.length drvs)
        (List.length shared)
        (List.length packages)
        (String.concat ~sep:"\n" group_lines)
    in
    write_text (Filename.concat directory "summary.md") summary;
    print_string summary;
    flush stdout;
    let bundle = Filename.concat directory "store" |> absolute in
    let needed_drvs =
      List.concat_map planned.groups ~f:(fun (group : Shared_plan.group) ->
        List.map group.roots ~f:(fun (edge : Plan.edge) -> edge.drv_path))
      |> unique
    in
    if needed_drvs <> []
    then
      store_copy
        process_mgr
        ~log:(Filename.concat logs "export.log")
        ~source:None
        ~destination:(Some ("file://" ^ bundle))
        needed_drvs;
    Option.iter
      (fun path ->
         let shared_matrix, package_matrix = Option.get matrices in
         append_outputs
           path
           [ "shared", Yojson.Safe.to_string shared_matrix
           ; "packages", Yojson.Safe.to_string package_matrix
           ; "has-shared", string_of_bool (shared <> [])
           ; "has-packages", string_of_bool (packages <> [])
           ])
      github_output;
    0)

type refreshed =
  { required_prerequisites : string list
  ; cache_cuts : string list
  ; cached_roots : string list
  ; builds : string list
  ; active_roots : Plan.edge list
  }

let refresh_group process_mgr ~log_dir ~stores graph (group : Shared_plan.group)
  =
  let available = Hashtbl.create 1024
  and checked = Hashtbl.create 1024
  and visited = Hashtbl.create 1024 in
  let prerequisites = ref []
  and cuts = ref []
  and cached_roots = ref []
  and builds = ref []
  and active_roots = ref [] in
  let query paths =
    let paths =
      unique paths
      |> List.filter ~f:(fun path -> not (Hashtbl.mem checked path))
    in
    let local, warning = Backend.valid_paths process_mgr ~log_dir paths in
    Option.iter fail warning;
    List.iter local ~f:(fun path -> Hashtbl.replace available path Plan.Local);
    let missing =
      List.filter paths ~f:(fun path -> not (Hashtbl.mem available path))
    in
    let cached = probe process_mgr ~log_dir stores missing in
    Hashtbl.iter (Hashtbl.replace available) cached;
    List.iter paths ~f:(fun path -> Hashtbl.replace checked path ())
  in
  let rec walk edges =
    let edges =
      List.filter edges ~f:(fun (edge, root) ->
        let key = edge, root in
        if Hashtbl.mem visited key
        then false
        else (
          Hashtbl.add visited key ();
          true))
    in
    if edges <> []
    then (
      (* External paths always go through the mandatory import below. Avoid
         probing them here before its retry and fallback policy applies. *)
      query
        (List.concat_map edges ~f:(fun ((edge : Plan.edge), _) ->
           if List.mem edge.drv_path ~set:group.members
           then selected graph edge
           else []));
      let next =
        List.concat_map edges ~f:(fun ((edge : Plan.edge), root) ->
          let node = Option.get (Plan.find graph edge.drv_path) in
          let paths = selected graph edge in
          if not (List.mem node.drv_path ~set:group.members)
          then (
            (* Stop at the ownership boundary even if the producer has not
               published yet. Descending would authorize a duplicate build. *)
            List.iter paths ~f:(fun path ->
              if not (List.mem path ~set:group.required_paths)
              then fail ("Unplanned prerequisite output: " ^ path));
            prerequisites := paths @ !prerequisites;
            cuts := paths @ !cuts;
            [])
          else
            let ready =
              paths <> []
              && List.for_all paths ~f:(fun path ->
                match availability available path with
                | Plan.Local -> true
                | Plan.Cached _ -> node.allow_substitutes
                | Plan.Missing -> false)
            in
            if ready
            then (
              if root
              then cached_roots := paths @ !cached_roots
              else cuts := paths @ !cuts;
              [])
            else (
              builds := node.drv_path :: !builds;
              if root then active_roots := edge :: !active_roots;
              List.map node.inputs ~f:(fun edge -> edge, false)))
      in
      walk next)
  in
  (* roots includes explicit output obligations to downstream groups. A cached
     parent never removes one of those independent publication obligations. *)
  walk (List.map group.roots ~f:(fun edge -> edge, true));
  { required_prerequisites = unique !prerequisites
  ; cache_cuts = unique !cuts
  ; cached_roots = unique !cached_roots
  ; builds = unique !builds
  ; active_roots = List.sort_uniq !active_roots ~cmp:Stdlib.compare
  }

module Paths = Set.Make (String)

(* A successful write can precede visibility on a cache's read endpoint. Retry
   only unfinished paths. Never turn an unavailable input into permission to
   build it. Each attempt has a separate log for diagnosing cache failures. *)
let read_outputs
      process_mgr
      ~clock
      ~logs
      ~prefix
      ~description
      ~action
      stores
      paths
  =
  let local paths =
    let valid, warning = Backend.valid_paths process_mgr ~log_dir:logs paths in
    Option.iter fail warning;
    valid
  in
  let paths = Paths.of_list paths in
  let pending =
    ref
      (match action with
      | `Verify -> paths
      | `Import _ ->
        Paths.diff paths (Paths.of_list (local (Paths.elements paths))))
  in
  let last_error = ref None in
  let rec attempt number delays =
    List.iteri stores ~f:(fun index source ->
      if not (Paths.is_empty !pending)
      then (
        let infos, warning =
          Backend.path_info
            process_mgr
            ~log_dir:logs
            ~store:source
            ~fresh:true
            (Paths.elements !pending)
        in
        Option.iter (fun message -> last_error := Some message) warning;
        let found =
          List.filter_map infos ~f:(fun (path, _) ->
            if Paths.mem path !pending then Some path else None)
        in
        if found <> []
        then (
          let log_path =
            Filename.concat
              logs
              (Printf.sprintf "%s-%d-%d.log" prefix index number)
          in
          let read =
            match action with
            | `Verify -> Backend.verify_from
            | `Import _ -> Backend.copy_from
          in
          let result = read process_mgr ~log_path ~source found in
          let finished =
            if Backend.successful result
            then found
            else (
              last_error :=
                Some
                  (Printf.sprintf
                     "Cache %s advertised outputs but their archives could not \
                      be read (%s): %s"
                     source
                     (Filename.basename log_path)
                     (Backend.error result));
              (* A failed batch copy can leave a valid subset in the store. *)
              match action with
              | `Verify -> []
              | `Import _ -> local found)
          in
          pending := Paths.diff !pending (Paths.of_list finished);
          match action with
          | `Import record when finished <> [] -> record finished
          | _ -> ())));
    if not (Paths.is_empty !pending)
    then
      match delays with
      | delay :: rest ->
        Printf.eprintf
          "%s: waiting %.0fs for %d cache outputs (attempt %d)\n%!"
          description
          delay
          (Paths.cardinal !pending)
          number;
        Eio.Time.Mono.sleep clock delay;
        attempt (number + 1) rest
      | [] ->
        fail
          (Printf.sprintf
             "%s unavailable after %d attempts: %s. %s"
             description
             number
             (String.concat ~sep:", " (Paths.elements !pending))
             (Option.value
                !last_error
                ~default:"No read cache advertised these paths."))
  in
  attempt 1 [ 1.; 2.; 4. ]

let check_owned graph (group : Shared_plan.group) roots local =
  let remaining =
    Plan.compute graph ~roots ~availability:(fun path ->
      if List.mem path ~set:local then Plan.Local else Plan.Missing)
  in
  if remaining.unknown <> []
  then
    fail
      ("Unresolved execution requirements: "
      ^ String.concat ~sep:", " remaining.unknown);
  let outside =
    List.filter remaining.builds ~f:(fun (node : Plan.node) ->
      not (List.mem node.drv_path ~set:group.members))
  in
  if outside <> []
  then
    fail
      ("Refusing to build another group's dependencies: "
      ^ String.concat
          ~sep:", "
          (List.map outside ~f:(fun (node : Plan.node) -> node.drv_path)))

let execute
      ?run_id
      ?attempt_id
      ?worker_id
      ~directory
      ~group_id
      ~copy_from
      (config : Engine.config)
      env
  =
  let process_mgr = Eio.Stdenv.process_mgr env in
  let clock = Eio.Stdenv.mono_clock env in
  Json.mkdir config.report_dir;
  let logs = Filename.concat config.report_dir "logs" in
  Json.mkdir logs;
  (try
     Unix.unlink (Filename.concat config.report_dir "execution-error.json")
   with
  | Unix.Unix_error (Unix.ENOENT, _, _) -> ());
  let manifest = Json.read (Filename.concat directory "execution-plan.json") in
  let trace =
    Shared_trace.create
      ~directory:config.report_dir
      ~manifest
      ~group_id
      ?run_id
      ?attempt_id
      ?worker_id
      env
  in
  let imported = ref []
  and published = ref []
  and required = ref []
  and original = ref []
  and cached_roots = ref []
  and refreshed_builds = ref [] in
  let write status extra =
    Json.atomic_write
      (Filename.concat config.report_dir "execution.json")
      (`Assoc
          ([ "version", `Int 1
           ; "group", `String group_id
           ; "status", `String status
           ; "imported", strings !imported
           ; "published", strings !published
           ; "plannedPrerequisites", strings !original
           ; "requiredPrerequisites", strings !required
           ; "cachedRoots", strings !cached_roots
           ; "refreshedBuilds", strings !refreshed_builds
           ]
          @ Shared_trace.context trace
          @ extra))
  in
  let run () =
    if Json.member "version" manifest <> `Int 1
    then fail "Unsupported execution plan version";
    let graph = unwrap (Plan.of_yojson (Json.member "graph" manifest)) in
    let saved = unwrap (Shared_plan.of_yojson (Json.member "plan" manifest)) in
    let cached = Hashtbl.create 1024 in
    List.iter
      (Json.strings (Json.member "cachedPaths" manifest))
      ~f:(fun path ->
        Hashtbl.replace
          cached
          path
          (Plan.Cached
             { references = []; download_size = None; nar_size = None }));
    let planned =
      unwrap
        (Shared_plan.create
           graph
           ~requests:saved.requests
           ~availability:(availability cached))
    in
    if Shared_plan.to_yojson planned <> Shared_plan.to_yojson saved
    then fail "Execution plan does not match its dependency graph and ownership";
    let group =
      match
        List.find_opt planned.groups ~f:(fun (g : Shared_plan.group) ->
          g.id = group_id)
      with
      | Some group -> group
      | None -> fail ("Unknown execution group " ^ group_id)
    in
    original := group.required_paths;
    let destination =
      match config.copy_to with
      | Some value -> value
      | None ->
        fail "--execute-plan requires --copy-to so completed work is published"
    in
    let stores =
      if copy_from = [] then Backend.substituters process_mgr else copy_from
    in
    let drvs =
      List.map group.roots ~f:(fun (edge : Plan.edge) -> edge.drv_path)
      |> unique
    in
    with_roots (fun gc_dir ->
      Shared_trace.phase trace "import_plan" (fun () ->
        store_copy
          process_mgr
          ~log:(Filename.concat logs "import-plan.log")
          ~source:
            (Some ("file://" ^ absolute (Filename.concat directory "store")))
          ~destination:None
          drvs;
        Backend.pin_derivations
          process_mgr
          ~root:(Filename.concat gc_dir "drv")
          drvs;
        let actual = Backend.graph process_mgr drvs in
        List.iter (Plan.nodes actual) ~f:(fun (node : Plan.node) ->
          match Plan.find graph node.drv_path with
          | Some expected
            when graph_json (Plan.of_nodes [ node ])
                 = graph_json (Plan.of_nodes [ expected ]) ->
            ()
          | _ ->
            fail ("Bundled derivation does not match plan: " ^ node.drv_path));
        (), "success", [ "derivationCount", `Int (List.length drvs) ]);
      let refreshed =
        Shared_trace.phase trace "refresh_cache" (fun () ->
          let refreshed =
            refresh_group process_mgr ~log_dir:logs ~stores graph group
          in
          required := refreshed.required_prerequisites;
          cached_roots := refreshed.cached_roots;
          refreshed_builds := refreshed.builds;
          write "running" [];
          ( refreshed
          , "success"
          , [ "plannedPrerequisites", strings group.required_paths
            ; "requiredPrerequisites", strings refreshed.required_prerequisites
            ; "cacheCuts", strings refreshed.cache_cuts
            ; "cachedRoots", strings refreshed.cached_roots
            ; "refreshedBuilds", strings refreshed.builds
            ] ))
      in
      Printf.printf
        "Group %s: %d remaining owned derivations; %d of %d prerequisites \
         still needed\n\
         %!"
        group.id
        (List.length refreshed.builds)
        (List.length refreshed.required_prerequisites)
        (List.length group.required_paths);
      Shared_trace.phase trace "import_prerequisites" (fun () ->
        read_outputs
          process_mgr
          ~clock
          ~logs
          ~prefix:"prerequisites"
          ~description:"Prerequisites"
          ~action:
            (`Import
                (fun paths ->
                  imported := unique (paths @ !imported);
                  write "running" []))
          stores
          refreshed.cache_cuts;
        List.iteri refreshed.cache_cuts ~f:(fun index path ->
          Backend.pin
            process_mgr
            ~root:(Filename.concat gc_dir ("input-" ^ string_of_int index))
            path);
        let output_paths =
          let possible =
            Plan.compute
              graph
              ~roots:refreshed.active_roots
              ~availability:(fun _ -> Plan.Missing)
          in
          List.concat_map possible.builds ~f:(fun (node : Plan.node) ->
            List.filter_map node.outputs ~f:snd)
          |> unique
        in
        let local, warning =
          Backend.valid_paths process_mgr ~log_dir:logs output_paths
        in
        Option.iter fail warning;
        check_owned graph group refreshed.active_roots local;
        write "running" [];
        ( ()
        , "success"
        , [ "imported", strings !imported
          ; "requiredPrerequisites", strings refreshed.required_prerequisites
          ; "pinned", strings refreshed.cache_cuts
          ] ));
      let prepared =
        ( graph
        , List.map group.roots ~f:(fun (edge : Plan.edge) ->
            let attrs =
              Json.list (Json.member "attributes" manifest)
              |> List.filter_map ~f:(fun record ->
                if Json.string (Json.member "drvPath" record) = edge.drv_path
                then
                  Some
                    (Json.string (Json.member "set" record)
                    ^ ":"
                    ^ Json.string (Json.member "attr" record))
                else None)
            in
            edge, if attrs = [] then [ edge.drv_path ] else unique attrs) )
      in
      let code =
        Shared_trace.phase trace "build" (fun () ->
          let code =
            Engine.run
              ~prepared
              ~substituters:stores
              ~allowed_builds:group.members
              ~event_context:(Shared_trace.identity trace)
              { config with flake = "execution-plan#" ^ group.id }
              env
          in
          ( code
          , (if code = 0
             then "success"
             else if code = 130
             then "cancelled"
             else "failed")
          , [ "exitCode", `Int code ] ))
      in
      if code <> 0
      then code
      else (
        Shared_trace.phase trace "publish" (fun () ->
          (* A skipped root can still be a publication obligation. Preserve
             every explicit root and output consumed by a downstream group. *)
          let boundary =
            List.concat_map
              planned.groups
              ~f:(fun (other : Shared_plan.group) ->
                if List.mem group.id ~set:other.needs
                then other.required_paths
                else [])
          in
          let owned_paths =
            List.concat_map group.members ~f:(fun drv ->
              let node = Option.get (Plan.find graph drv) in
              List.filter_map node.outputs ~f:snd)
          in
          let handoff =
            List.filter boundary ~f:(fun path -> List.mem path ~set:owned_paths)
            |> unique
          in
          let publish =
            unique (List.concat_map group.roots ~f:(selected graph) @ handoff)
          in
          let present =
            probe process_mgr ~log_dir:logs [ destination ] publish
          in
          let missing =
            List.filter publish ~f:(fun path -> not (Hashtbl.mem present path))
          in
          read_outputs
            process_mgr
            ~clock
            ~logs
            ~prefix:"publish-import"
            ~description:"Completed outputs"
            ~action:(`Import (fun _ -> ()))
            stores
            missing;
          List.iteri missing ~f:(fun index path ->
            Backend.pin
              process_mgr
              ~root:(Filename.concat gc_dir ("publish-" ^ string_of_int index))
              path;
            let result =
              Backend.copy
                process_mgr
                ~log_path:
                  (Filename.concat logs (Printf.sprintf "publish-%d.log" index))
                ~destination
                path
            in
            require_success "Cannot publish owned outputs" result);
          let available =
            probe process_mgr ~log_dir:logs [ destination ] publish
          in
          if
            List.exists publish ~f:(fun path ->
              not (Hashtbl.mem available path))
          then fail "Published outputs are not visible in the destination cache";
          read_outputs
            process_mgr
            ~clock
            ~logs
            ~prefix:"handoff"
            ~description:"Published prerequisites"
            ~action:`Verify
            stores
            handoff;
          published := publish;
          Printf.printf
            "Published and verified %d outputs for %s\n%!"
            (List.length publish)
            group.id;
          ( ()
          , "success"
          , [ "published", strings publish
            ; "copied", strings missing
            ; "verifiedPrerequisites", strings handoff
            ] ));
        0))
  in
  Fun.protect
    ~finally:(fun () -> Shared_trace.close trace)
    (fun () ->
       write "running" [];
       match Shared_trace.with_signals env run with
       | code ->
         let status =
           if code = 0
           then "success"
           else if code = 130
           then "cancelled"
           else "failed"
         in
         Shared_trace.finish trace ~status [ "exitCode", `Int code ];
         write status [ "exitCode", `Int code ];
         code
       | exception exn ->
         let backtrace = Printexc.get_raw_backtrace () in
         let error = [ "error", `String (Printexc.to_string exn) ] in
         let status = Shared_trace.exception_status exn in
         Shared_trace.finish trace ~status error;
         write status error;
         Printexc.raise_with_backtrace exn backtrace)
