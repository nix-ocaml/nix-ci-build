(* The harness installs this executable as nix, nix-store and nix-eval-jobs.
   Each invocation is a real process sharing a local store and remote caches
   with the other invocations in the fixture. *)
module Json = Yojson.Safe
module Paths = Set.Make (String)
open Json.Util

let file = Filename.concat (Sys.getenv "NIX_CI_FIXTURE")
let config = Json.from_file (file "fixture.json")
let remote = "https://cache.fixture.invalid"
let str s = `String s
let strings xs = `List (List.map str xs)
let print_json x = print_endline (Json.to_string x)
let default fallback = function `Null -> fallback | v -> v
let fields x = to_assoc (default (`Assoc []) x)
let list x = to_list (default (`List []) x)
let names x = List.map fst (fields x)
let paths x = List.map to_string (list x)
let get key obj = member key (default (`Assoc []) obj)
let string key obj = to_string (get key obj)
let flag key obj = get key obj = `Bool true
let number key fallback obj = to_int (default (`Int fallback) (get key obj))
let set k v obj = `Assoc ((k, v) :: List.remove_assoc k (fields obj))
let merge a b = List.fold_left (fun o (k, v) -> set k v o) a (fields b)
let path_set x = Paths.of_list (paths x)

let include_paths key xs obj =
  set
    key
    (strings (List.sort_uniq String.compare (xs @ paths (get key obj))))
    obj

let delay ?(default_seconds = 0.) key obj =
  let seconds = get key obj |> default (`Float default_seconds) |> to_number in
  if seconds > 0. then Unix.sleepf seconds

let nodes = get "derivations" config
let node drv = get drv nodes
let outputs node = get "outputs" node

let output_paths node =
  List.map (fun (_, path) -> to_string path) (fields (outputs node))

let substituters =
  get "substituters" config |> default (strings [ remote ]) |> paths

let producers =
  let table = Hashtbl.create 32 in
  List.iter
    (fun (drv, n) ->
       List.iter (fun path -> Hashtbl.replace table path drv) (output_paths n))
    (fields nodes);
  table

let with_lock name f =
  let fd = Unix.openfile (file name) [ O_CREAT; O_RDWR; O_CLOEXEC ] 0o600 in
  Fun.protect
    ~finally:(fun () -> Unix.close fd)
    (fun () ->
       Unix.lockf fd F_LOCK 0;
       f ())

(* Acquire output locks in a single order. A builder can lose the race to
   another builder or a concurrent import while it is realizing dependencies. *)
let with_output_locks outputs f =
  List.fold_right
    (fun output next () ->
       with_lock (Filename.basename output ^ ".output.lock") next)
    (List.sort_uniq String.compare outputs)
    f
    ()

module Store = struct
  (* Writers lock the entire read/modify/rename. Readers see a complete
     version. *)
  let read () = Json.from_file (file "state.json")

  let update f =
    with_lock "state.lock" (fun () ->
      let state, result = f (read ()) in
      let tmp = file (Printf.sprintf "state.%d.tmp" (Unix.getpid ())) in
      Json.to_file tmp state;
      Sys.rename tmp (file "state.json");
      result)

  let change f = update (fun s -> f s, ())

  let increment key obj =
    let count = number key 0 obj + 1 in
    set key (`Int count) obj, count

  let available state = function
    | None -> path_set (get "local" state)
    | Some url -> path_set (get url (get "remote" state))

  let contains state store outputs =
    let known = available state store in
    List.for_all (fun p -> Paths.mem p known) outputs

  let local outputs = contains (read ()) None outputs

  let publish url xs state =
    set "remote" (include_paths url xs (get "remote" state)) state
end

let record kind data =
  let item =
    `Assoc
      (("kind", str kind)
      :: ("time", `Float (Unix.gettimeofday ()))
      :: ("pid", `Int (Unix.getpid ()))
      :: data)
  in
  with_lock "trace.lock" (fun () ->
    Out_channel.with_open_gen
      [ Open_wronly; Open_creat; Open_append; Open_binary ]
      0o600
      (file "trace.jsonl")
      (fun channel ->
         output_string channel (Json.to_string item);
         output_char channel '\n'))

let barrier name =
  record "barrier_waiting" [ "name", str name ];
  let released = file ("release-" ^ name) in
  let deadline = Unix.gettimeofday () +. 25. in
  while not (Sys.file_exists released) do
    if Unix.gettimeofday () >= deadline
    then failwith ("fixture barrier timed out: " ^ name);
    Unix.sleepf 0.01
  done;
  record "barrier_released" [ "name", str name ]

let wait key obj = Option.iter barrier (to_string_option (get key obj))

let emit action data =
  Printf.eprintf
    "@nix %s\n%!"
    (Json.to_string (`Assoc (("action", str action) :: data)))

let message text = emit "msg" [ "level", `Int 0; "msg", str text ]

let start kind text fields =
  let id = Store.update (Store.increment "activity") in
  emit
    "start"
    [ "id", `Int id
    ; "type", `Int kind
    ; "level", `Int 3
    ; "text", str text
    ; "fields", `List fields
    ; "parent", `Int 0
    ];
  id

let result id kind line =
  emit "result" [ "id", `Int id; "type", `Int kind; "fields", strings [ line ] ]

let stop id = emit "stop" [ "id", `Int id ]
let tool = Filename.basename Sys.argv.(0)
let raw_args = List.tl (Array.to_list Sys.argv)
let fresh = List.mem "narinfo-cache-negative-ttl" raw_args

let rec strip_options = function
  | ("--experimental-features" | "--extra-experimental-features") :: _ :: rest
  | "--option" :: _ :: _ :: rest
  | ("--accept-flake-config" | "--show-trace" | "--offline") :: rest ->
    strip_options rest
  | arg :: rest -> arg :: strip_options rest
  | [] -> []

let args = strip_options raw_args
let has flag = List.mem flag args

let option flag =
  let prefix = flag ^ "=" in
  let rec find = function
    | key :: value :: _ when key = flag -> Some value
    | arg :: _ when String.starts_with ~prefix arg ->
      Some
        (String.sub
           arg
           (String.length prefix)
           (String.length arg - String.length prefix))
    | _ :: rest -> find rest
    | [] -> None
  in
  find args

let input_paths () =
  let rec collect = function
    | ( "--store" | "--to" | "--from" | "--log-format" | "--max-jobs"
      | "--cores" | "--timeout" | "--max-silent-time" | "--out-link"
      | "--add-root" | "--substituters" | "--extra-substituters" )
      :: _
      :: rest ->
      collect rest
    | path :: rest when String.starts_with ~prefix:"/nix/store/" path ->
      path :: collect rest
    | _ :: rest -> collect rest
    | [] -> []
  in
  let given = collect args in
  if has "--stdin"
  then
    given
    @ (In_channel.input_all stdin
      |> String.split_on_char '\n'
      |> List.map String.trim
      |> List.filter (( <> ) ""))
  else given

let recursive = has "--recursive" || has "-r"
let drv_path path = List.hd (String.split_on_char '^' path)

let derivations () =
  let roots = input_paths () in
  let rec visit seen drv =
    let n = node drv in
    if Paths.mem drv seen || n = `Null
    then seen
    else List.fold_left visit (Paths.add drv seen) (names (get "inputDrvs" n))
  in
  let selected =
    if roots = []
    then List.sort String.compare (names nodes)
    else if recursive
    then
      Paths.elements
        (List.fold_left visit Paths.empty (List.map drv_path roots))
    else List.sort_uniq String.compare roots
  in
  let describe drv =
    let n = node drv in
    let name = get "name" n in
    let output (key, path) = key, `Assoc [ "path", path ] in
    let env =
      merge
        (`Assoc [ "name", name; "out", get "out" (outputs n) ])
        (get "env" n)
    in
    ( drv
    , `Assoc
        [ "name", name
        ; "system", default (str "x86_64-linux") (get "system" n)
        ; "outputs", `Assoc (List.map output (fields (outputs n)))
        ; "inputDrvs", default (`Assoc []) (get "inputDrvs" n)
        ; "inputSrcs", `List []
        ; "env", env
        ; "builder", str "/bin/sh"
        ; "args", `List []
        ] )
  in
  record
    "derivation_query"
    [ "roots", strings roots; "returned", strings selected ];
  print_json (`Assoc (List.map describe selected));
  0

let references path =
  match Hashtbl.find_opt producers path with
  | None -> []
  | Some drv ->
    let n = node drv in
    (match get "references" n with
    | `Null ->
      List.concat_map
        (fun drv -> output_paths (node drv))
        (names (get "inputDrvs" n))
    | xs -> paths xs)

let closure paths =
  let seen = Hashtbl.create 32
  and pending = Queue.create () in
  let enqueue path =
    if not (Hashtbl.mem seen path)
    then (
      Hashtbl.add seen path ();
      Queue.add path pending)
  in
  List.iter enqueue paths;
  let rec loop acc =
    match Queue.take_opt pending with
    | None -> List.rev acc
    | Some path ->
      List.iter enqueue (references path);
      loop (path :: acc)
  in
  loop []

let store = option "--store"
let store_json = Option.fold ~none:`Null ~some:str store

let error message code =
  prerr_endline message;
  code

let invalid_path path =
  error (Printf.sprintf "error: path '%s' is not valid" path) 1

let check_validity () =
  let requested = input_paths () in
  record
    "validity_query"
    [ "paths", strings requested; "store", store_json; "fresh", `Bool fresh ];
  let failure = get "validity_error" config in
  if failure <> `Null && get "store" failure = store_json
  then (
    Option.iter print_endline (to_string_option (get "stdout" failure));
    error (string "message" failure) (number "exit" 1 failure))
  else
    let available = Store.available (Store.read ()) store in
    let missing =
      List.filter (fun p -> not (Paths.mem p available)) requested
    in
    if has "--print-invalid"
    then (
      List.iter print_endline missing;
      0)
    else match missing with [] -> 0 | path :: _ -> invalid_path path

let query_available requested =
  match store with
  | Some url when fresh ->
    let gate = get url (get "query_barriers" config) in
    (if gate <> `Null
     then
       let hit = get "after_cache_hit" gate in
       let known =
         get (string "store" hit) (get "queried_cache_hits" (Store.read ()))
       in
       if List.mem (string "path" hit) (paths known) then wait "name" gate);
    Store.update (fun s ->
      let available = Store.available s store in
      let hits = List.filter (fun p -> Paths.mem p available) requested in
      let all = include_paths url hits (get "queried_cache_hits" s) in
      set "queried_cache_hits" all s, available)
  | _ -> Store.available (Store.read ()) store

let path_info () =
  let requested = input_paths () in
  record "path_info" [ "paths", strings requested; "store", store_json ];
  let available = query_available requested in
  let requested = if has "--all" then Paths.elements available else requested in
  let requested = if recursive then closure requested else requested in
  let valid path = Paths.mem path available in
  let missing = List.filter (fun p -> not (valid p)) requested in
  let describe path =
    if not (valid path)
    then path, `Null
    else
      let drv = Hashtbl.find_opt producers path in
      let n = Option.fold ~none:`Null ~some:node drv in
      ( path
      , `Assoc
          [ "path", str path
          ; "deriver", Option.fold ~none:`Null ~some:str drv
          ; "narHash", str "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
          ; "narSize", default (`Int 1024) (get "narSize" n)
          ; "downloadSize", default (`Int 512) (get "downloadSize" n)
          ; "references", strings (references path)
          ; "valid", `Bool true
          ; "registrationTime", `Int 0
          ; "ultimate", `Bool false
          ] )
  in
  let output =
    if missing = [] then `Null else get "path_info_missing_output" config
  in
  (if not (has "--json")
   then List.iter (fun p -> if valid p then print_endline p) requested
   else if flag "path_info_malformed_json" config
   then print_endline "{\"unfinished\":"
   else
     match output with
     | `String "partial" ->
       let first = List.find_opt valid requested in
       print_json (`Assoc (List.map describe (Option.to_list first)))
     | `String "none" -> ()
     | _ -> print_json (`Assoc (List.map describe requested)));
  let status =
    match missing with
    | [] -> 0
    | first :: _ ->
      if output <> `Null
      then (
        prerr_endline "don't know how to build these paths:";
        List.iter (Printf.eprintf "  %s\n") missing);
      invalid_path first
  in
  let failure = get "path_info_error" config in
  if
    failure <> `Null
    && get "store" failure = store_json
    && ((not (flag "fresh_only" failure)) || fresh)
    && (get "paths" failure = `Null
       || Paths.equal (path_set (get "paths" failure)) (Paths.of_list requested)
       )
  then (
    let code = number "exit" 1 failure in
    record
      "path_info_failed"
      [ "paths", strings requested; "store", store_json; "exit", `Int code ];
    error (string "message" failure) code)
  else status

let substitute drv n requested source =
  with_output_locks requested (fun () ->
    if not (Store.local requested)
    then (
      let id =
        start 108 "copying path" [ str (List.hd requested); str source ]
      in
      wait "download_barrier" n;
      delay "download_delay" n;
      Store.change (include_paths "local" requested);
      record "substituted" [ "drv", str drv; "outputs", strings requested ];
      stop id);
    true)

let publish_after_build drv state =
  List.fold_left
    (fun s (path, trigger) ->
       if string "after_build" trigger <> drv
       then s
       else
         match get "store" trigger with
         | `String "local" | `Null -> include_paths "local" [ path ] s
         | `String url -> Store.publish url [ path ] s
         | _ -> failwith "Invalid store")
    state
    (fields (get "cache_after" config))

let run_builder drv n =
  let attempt =
    Store.update (fun s ->
      let attempts, attempt = Store.increment drv (get "attempts" s) in
      set "attempts" attempts s, attempt)
  in
  let info = [ "drv", str drv; "attempt", `Int attempt ] in
  record "build_started" info;
  let id =
    start
      105
      (Printf.sprintf "building '%s'" drv)
      [ str drv; str ""; `Int 1; `Int 1 ]
  in
  result id 104 "buildPhase";
  let log =
    match get "log" n with
    | `Null -> [ "fixture build output for " ^ string "name" n ]
    | lines -> paths lines
  in
  List.iter (result id 101) log;
  wait "barrier" n;
  delay ~default_seconds:0.01 "delay" n;
  let fail reason =
    message
      (Printf.sprintf
         "error: builder for '%s' failed with exit code 1; last log lines:\n\
         \       > %s"
         drv
         reason);
    stop id;
    record "build_failed" (("behavior", get "behavior" n) :: info);
    false
  in
  match get "behavior" n with
  | `String "transient" when attempt <= number "fail_attempts" 1 n ->
    fail
      "unable to download 'https://fixture.invalid/source.tar.gz': HTTP error \
       504 (Gateway Timeout)"
  | `String "fail" ->
    fail (to_string (default (str "fixture compiler error") (get "failure" n)))
  | _ ->
    let outputs = output_paths n in
    Store.change (fun s ->
      s
      |> include_paths "local" outputs
      |> set "built" (`List (list (get "built" s) @ [ str drv ]))
      |> publish_after_build drv);
    stop id;
    record "build_finished" (("outputs", strings outputs) :: info);
    true

(* Try substitution before traversing dependencies. Recheck the local store
   after acquiring the output locks, as an import may have won the race. *)
let rec realize ?(selected = [ "*" ]) drv =
  let n = node drv in
  let requested =
    if List.mem "*" selected
    then output_paths n
    else List.map (fun name -> string name (outputs n)) selected
  in
  let state = Store.read () in
  let cached_in source = Store.contains state (Some source) requested in
  let source =
    if default (str "1") (get "allowSubstitutes" (get "env" n)) = str "1"
    then List.find_opt cached_in substituters
    else None
  in
  if Store.contains state None requested
  then true
  else
    match source with
    | Some url -> substitute drv n requested url
    | None ->
      record "substitution_miss" [ "drv", str drv ];
      let failures =
        List.fold_left
          (fun count (dep, selected) ->
             if realize ~selected:(paths selected) dep then count else count + 1)
          0
          (fields (get "inputDrvs" n))
      in
      if failures > 0
      then (
        message
          (Printf.sprintf
             "error: %d dependencies of derivation '%s' failed to build"
             failures
             drv);
        false)
      else
        with_output_locks (output_paths n) (fun () ->
          if Store.local requested
          then (
            record
              "build_avoided"
              [ "drv", str drv; "outputs", strings requested ];
            true)
          else run_builder drv n)

let download item =
  let path = string "path" item in
  if not (Store.local [ path ])
  then (
    let id =
      start 108 "copying runtime closure path" [ str path; str remote ]
    in
    wait "barrier" item;
    delay "seconds" item;
    Store.change (include_paths "local" [ path ]);
    stop id;
    record "runtime_download_finished" [ "path", str path ])

let build () =
  let roots = List.map drv_path (input_paths ()) in
  if has "--dry-run"
  then (
    print_json
      (`List
          (List.map
             (fun drv ->
                `Assoc [ "drvPath", str drv; "outputs", outputs (node drv) ])
             roots));
    0)
  else
    let request = get "request_wait" config in
    if request <> `Null
    then (
      let id = start 111 (string "reason" request) [] in
      wait "barrier" request;
      stop id);
    List.iter download (list (get "runtime_downloads" config));
    let results = List.map (fun drv -> realize drv) roots in
    if List.for_all Fun.id results then 0 else 100

let import_paths source requested =
  let options =
    List.fold_left
      (fun opts path -> merge opts (get path (get "import_by_path" config)))
      (get "import" config)
      requested
  in
  let available, attempt =
    Store.update (fun s ->
      let state, attempt = Store.increment "import_attempts" s in
      state, (Store.contains s (Some source) requested, attempt))
  in
  let info = [ "paths", strings requested; "source", str source ] in
  record "import_started" (("attempt", `Int attempt) :: info);
  if not available
  then error "error: fixture import requested unavailable cache outputs" 96
  else (
    wait "before_lock_barrier" options;
    if get "behavior" options = str "hang_before_lock" then Unix.sleepf 25.;
    let status =
      with_output_locks requested (fun () ->
        wait "barrier" options;
        delay "delay" options;
        if get "behavior" options = str "fail"
        then (
          let message =
            default
              (str "error: HTTP error 504 importing fixture output")
              (get "error" options)
            |> to_string
          in
          let tag =
            if flag "tag_attempts" options
            then Printf.sprintf " (attempt %d)" attempt
            else ""
          in
          prerr_endline (message ^ tag);
          record "import_failed" info;
          1)
        else (
          Store.change (fun s ->
            s
            |> include_paths "local" requested
            |> include_paths "imported" requested);
          record "import_finished" info;
          0))
    in
    (* Release output locks before this subprocess exits. *)
    Option.iter
      (fun name -> barrier (Printf.sprintf "%s-%d" name attempt))
      (to_string_option (get "exit_barrier" options));
    status)

let export_paths destination requested =
  if not (Store.local requested)
  then error "fixture: copy called for an unrealized output" 96
  else
    let info = [ "paths", strings requested; "destination", str destination ] in
    record "copy_started" info;
    wait "copy_barrier" config;
    delay "copy_delay" config;
    if flag "copy_failure" config
    then error "error: cache upload fixture failure" 1
    else (
      Store.change (fun s ->
        let copies = list (get "copied" s) @ List.map str requested in
        s |> set "copied" (`List copies) |> Store.publish destination requested);
      record "copy_finished" info;
      0)

let copy () =
  let requested = input_paths () in
  if
    List.exists
      (fun p -> String.contains p '^' || String.ends_with ~suffix:".drv" p)
      requested
  then error "fixture: copying must never realize a derivation" 97
  else
    match option "--from", option "--to" with
    | Some source, _ -> import_paths source requested
    | None, Some target -> export_paths target requested
    | None, None -> error "fixture: missing store" 96

let pin root =
  let requested = input_paths () in
  if not (Store.local requested)
  then error "fixture: GC pin attempted to realize an unavailable output" 96
  else
    let content = String.concat "\n" requested in
    Out_channel.with_open_bin root (fun ch -> output_string ch content);
    print_endline content;
    0

let evaluate () =
  let rec loop index = function
    | [] -> ()
    | _ when get "eval_invalid_after" config = `Int index ->
      print_endline "{invalid evaluation JSON"
    | job :: rest ->
      print_json job;
      delay "eval_delay" config;
      loop (index + 1) rest
  in
  loop 0 (list (get "jobs" config));
  Option.iter prerr_endline (to_string_option (get "evaluation_stderr" config));
  number "evaluation_exit" 0 config

let version () =
  match get tool (get "version_responses" config) with
  | `Null ->
    print_endline
      (if tool = "nix-eval-jobs"
       then "nix-eval-jobs 2.35.0"
       else "nix (Nix) 2.35.3");
    0
  | response ->
    Option.iter print_endline (to_string_option (get "stdout" response));
    Option.iter prerr_endline (to_string_option (get "stderr" response));
    number "exit" 0 response

let show_config () =
  if has "--json"
  then
    print_json
      (`Assoc
          [ "substituters", `Assoc [ "value", strings substituters ]
          ; ( "experimental-features"
            , `Assoc [ "value", strings [ "nix-command"; "flakes" ] ] )
          ])
  else print_endline (String.concat " " substituters);
  0

let run () =
  record
    "command"
    [ "tool", str tool; "args", strings args; "rawArgs", strings raw_args ];
  match tool, args with
  | _, [ "--version" ] -> version ()
  | "nix-eval-jobs", _ -> evaluate ()
  | "nix-store", _ when has "--check-validity" -> check_validity ()
  | "nix-store", _ ->
    (match option "--add-root" with
    | Some path -> pin path
    | None ->
      error
        ("fixture: unsupported nix-store command: " ^ String.concat " " args)
        95)
  | "nix", ("config" :: "show" :: _ | "show-config" :: _) -> show_config ()
  | "nix", ("derivation" :: "show" :: _ | "show-derivation" :: _) ->
    derivations ()
  | "nix", "path-info" :: _ -> path_info ()
  | "nix", "build" :: _ -> build ()
  | "nix", "copy" :: _ -> copy ()
  | "nix", "log" :: _ ->
    List.iter
      (fun path -> List.iter print_endline (paths (get "log" (node path))))
      (input_paths ());
    0
  | _ ->
    error
      ("fixture: unsupported command: " ^ tool ^ " " ^ String.concat " " args)
      94

let () = exit (run ())
