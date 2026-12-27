(* The fixture talks to the real CLI through its files and processes only. *)
include Test_support

let remote = "https://cache.fixture.invalid"
let destination = "https://uploads.fixture.invalid"
let copy_to = [ "--copy-to"; destination ]

let store_path ?(drv = false) name =
  let kind, suffix = if drv then "drv:", ".drv" else "out:", "" in
  let digest = Digest.to_hex (Digest.string (kind ^ name)) in
  "/nix/store/" ^ digest ^ "-" ^ name ^ suffix

type behavior =
  | Build
  | Fail
  | Transient of int

type cache_status =
  | Not_built
  | Cached
  | Local

let cache_json = function
  | Not_built -> str "notBuilt"
  | Cached -> str "cached"
  | Local -> str "local"

type node =
  { drv : string
  ; name : string
  ; outputs : (string * string) list
  ; inputs : Json.t
  }

type t =
  { dir : string
  ; report : string
  ; summary : string
  ; mutable config : (string * Json.t) list
  ; mutable derivations : (string * Json.t) list
  ; mutable jobs : Json.t list
  ; mutable local : string list
  ; mutable cached : string list
  ; mutable invocation : int
  ; mutable process : process option
  }

let set f key value = f.config <- (key, value) :: List.remove_assoc key f.config
let out node = List.assoc "out" node.outputs
let outputs node = List.map snd node.outputs
let by_drv node = is "drvPath" node.drv

let activity snapshot node =
  find "drvPath" node.drv (list "derivations" snapshot)

let system = str "x86_64-linux"

let node
      f
      ?(deps = [])
      ?(outputs = [ "out" ])
      ?barrier
      ?(behavior = Build)
      ?references
      ?(extra = [])
      name
  =
  let drv = store_path ~drv:true name in
  let outputs =
    List.map
      (fun key ->
         key, store_path (if key = "out" then name else name ^ "-" ^ key))
      outputs
  in
  let inputs = `Assoc (List.map (fun n -> n.drv, strings [ "out" ]) deps) in
  let fields =
    [ "name", str name
    ; "system", system
    ; "inputDrvs", inputs
    ; "outputs", `Assoc (List.map (fun (k, v) -> k, str v) outputs)
    ]
    @ (match behavior with
      | Build -> []
      | Fail -> [ "behavior", str "fail" ]
      | Transient attempts ->
        [ "behavior", str "transient"; "fail_attempts", `Int attempts ])
    @ List.filter_map
        Fun.id
        [ Option.map (fun s -> "barrier", str s) barrier
        ; Option.map (fun xs -> "references", strings xs) references
        ]
    @ extra
  in
  f.derivations <- (drv, `Assoc fields) :: f.derivations;
  { drv; name; outputs; inputs }

let add_job f ?(cache = Not_built) ?attr ?(unknown = []) node =
  let attr = Option.value ~default:("packages." ^ node.name) attr in
  let outputs =
    List.map
      (fun (k, v) -> k, if List.mem k unknown then `Null else str v)
      node.outputs
  in
  let job =
    `Assoc
      [ "attr", str attr
      ; "attrPath", strings (String.split_on_char '.' attr)
      ; "drvPath", str node.drv
      ; "name", str node.name
      ; "system", system
      ; "inputDrvs", node.inputs
      ; "outputs", `Assoc outputs
      ; "cacheStatus", cache_json cache
      ]
  in
  f.jobs <- job :: f.jobs

let root
      f
      ?attr
      ?cache
      ?unknown
      ?deps
      ?outputs
      ?barrier
      ?behavior
      ?references
      ?extra
      name
  =
  let n = node f ?deps ?outputs ?barrier ?behavior ?references ?extra name in
  add_job f ?attr ?cache ?unknown n;
  n

let prepare f =
  let config =
    `Assoc
      (("jobs", `List (List.rev f.jobs))
      :: ("derivations", `Assoc f.derivations)
      :: f.config)
  in
  Json.to_file (f.dir / "fixture.json") config;
  let other_sources =
    match member "substituters" config with
    | `Null -> []
    | _ ->
      values "substituters" config
      |> List.filter_map (fun source ->
        if source = remote then None else Some (source, `List []))
  in
  Json.to_file
    (f.dir / "state.json")
    (`Assoc
        [ "local", strings f.local
        ; "remote", `Assoc ((remote, strings f.cached) :: other_sources)
        ; "attempts", `Assoc []
        ; "activity", `Int 0
        ; "built", `List []
        ; "copied", `List []
        ; "imported", `List []
        ; "import_attempts", `Int 0
        ])

let state f = Json.from_file (f.dir / "state.json")
let snapshot f = Json.from_file (f.report / "results.json")
let summary f = read f.summary
let log_path f = f.dir / sprintf "invocation-%d.log" f.invocation
let output f = read (log_path f)
let trace_path f = f.dir / "trace.jsonl"
let events_path f = f.report / "events.jsonl"

let expect_attempts f attempts =
  expect
    (state f)
    "attempts"
    (`Assoc (List.map (fun (n, v) -> n.drv, `Int v) attempts))

let expect_built_once f nodes =
  expect_attempts f (List.map (fun n -> n, 1) nodes)

(* Match the fake tools' advisory lock and atomic rename, including when a
   follower is probing the same state concurrently with publication. *)
let change_state f update =
  let fd =
    Unix.openfile (f.dir / "state.lock") [ O_CREAT; O_RDWR; O_CLOEXEC ] 0o600
  in
  Fun.protect
    ~finally:(fun () -> Unix.close fd)
    (fun () ->
       Unix.lockf fd F_LOCK 0;
       let tmp = f.dir / "state-test.tmp" in
       Json.to_file tmp (update (state f));
       Sys.rename tmp (f.dir / "state.json"))

let replace obj key value =
  `Assoc ((key, value) :: List.remove_assoc key (J.to_assoc obj))

let add_paths obj key paths =
  let paths = List.sort_uniq String.compare (paths @ values key obj) in
  replace obj key (strings paths)

let publish f ?(store = remote) paths =
  change_state f (fun s ->
    replace s "remote" (add_paths (member "remote" s) store paths))

let make_local f paths = change_state f (fun s -> add_paths s "local" paths)
let release f name = write (f.dir / ("release-" ^ name)) ""

let rec tree path =
  if Sys.is_directory path
  then
    path
    :: List.concat_map
         (fun name -> tree (path / name))
         (Array.to_list (Sys.readdir path))
  else [ path ]

let all_logs f =
  tree f.report
  |> List.filter (fun path -> Filename.check_suffix path ".log")
  |> List.map read
  |> String.concat "\n"

let safe_logs f snapshot =
  List.iter
    (fun path ->
       let name = Filename.basename path in
       if
         String.length name > 255
         || String.exists (String.contains "\"<>:|*?\\\r\n") name
       then fail "Unsafe artifact name %S" name)
    (tree f.report);
  List.iter
    (fun section ->
       List.iter
         (fun obj ->
            match member "logPath" obj with
            | `String path when path <> "" ->
              if (Unix.stat (f.report / path)).st_kind <> S_REG
              then fail "Missing log %S" path
            | _ -> ())
         (list section snapshot))
    [ "jobs"; "derivations"; "uploads"; "cacheReuse"; "rootFailures" ]

let live f =
  match f.process with Some process -> poll process = None | None -> false

let parse_record line =
  if not (String.is_valid_utf_8 line)
  then raise (Yojson.Json_error "Invalid UTF-8 in JSONL record");
  Json.from_string line

let read_jsonl f path =
  if not (Sys.file_exists path)
  then []
  else
    (* A live writer can be halfway through a UTF-8 character. If it exits
       during the read, validate a fresh snapshot through the end of file. *)
    let writing = live f in
    let data = read path in
    let running = writing && live f in
    let records = lines (if writing && not running then read path else data) in
    match List.rev records with
    | last :: rev when running || last = "" -> List.rev_map parse_record rev
    | _ -> List.map parse_record records

let trace f = read_jsonl f (trace_path f)
let events f = read_jsonl f (events_path f)
let traces f name = List.filter (kind name) (trace f)
let reports f name = List.filter (event name) (events f)

let commands f command =
  List.filter
    (fun entry ->
       is "tool" "nix" entry
       &&
       match values "args" entry with
       | first :: _ -> first = command
       | [] -> false)
    (traces f "command")

let no_commands f names =
  List.iter
    (fun name ->
       if commands f name <> [] then fail "Unexpected nix %s invocation" name)
    names

let no_reuse f snapshot =
  expect snapshot "cacheReuse" (`List []);
  check
    (not
       (List.exists
          (fun e ->
             event "cache-refresh" e
             || String.starts_with ~prefix:"cache-import" (string "type" e))
          (events f)))
    "Unexpected cache follower activity"

let history f entries =
  let path = f.dir / "history.json" in
  Json.to_file
    path
    (`Assoc
        [ "version", `Int 1; "derivations", `List entries; "jobs", `List [] ]);
  [ "--history"; path ]

let observe ?timeout f description probe =
  until ?timeout description (fun () ->
    let running = live f in
    match probe () with
    | None when not running ->
      fail "Process exited while waiting for %s" description
    | result -> result)

let wait ?timeout f description pred =
  observe ?timeout f description (fun () -> if pred () then Some () else None)

let observe_snapshot f pred =
  observe f "live report" (fun () ->
    if not (Sys.file_exists (f.report / "results.json"))
    then None
    else
      let current = snapshot f in
      if pred current then Some current else None)

let wait_for_build f n =
  observe_snapshot f (fun s ->
    List.exists
      (fun e -> by_drv n e && status "building" e)
      (list "derivations" s))

let wait_trace f name pred =
  wait f name (fun () -> List.exists pred (traces f name))

let wait_event f name pred =
  wait f name (fun () -> List.exists pred (reports f name))

let wait_heartbeats f =
  let count_status () =
    count (String.starts_with ~prefix:"STATUS ") (lines (output f))
  in
  let before = count_status () in
  wait ~timeout:5. f "three more heartbeats" (fun () ->
    count_status () >= before + 3)

let signal f signum =
  let process = Option.get f.process in
  check (live f) "Child exited before signal";
  Unix.kill process.pid signum

let with_child f ?timeout ?(during = Fun.id) child =
  with_process
    ?timeout
    ~during:(fun process ->
      f.process <- Some process;
      during ())
    child

let version_env = "NIX_CI_BUILD_NIX_EVAL_JOBS_VERSION"
let github_actions = [ "GITHUB_ACTIONS", "true" ]

let fixture_env f env =
  let vars =
    env
    @ [ "NIX_CI_FIXTURE", f.dir
      ; "PATH", f.dir / "bin"
      ; "NO_COLOR", "1"
      ; "TERM", "dumb"
      ]
  in
  let unset key =
    String.starts_with ~prefix:"GITHUB_" key
    || List.mem key [ "NIX_CONFIG"; "NIX_REMOTE"; "NIX_STORE_DIR"; version_env ]
  in
  environment ~unset vars

let invoke ?(env = []) ?(timeout = 60.) ?during f args =
  prepare f;
  f.invocation <- f.invocation + 1;
  let default key value = if List.mem key args then [] else [ key; value ] in
  let executable = Sys.argv.(1) in
  let command =
    [ executable
    ; "--flake"
    ; "fixture"
    ; "--report-dir"
    ; f.report
    ; "--output"
    ; f.summary
    ]
    @ default "--jobs" "1"
    @ default "--heartbeat" "0.05"
    @ args
  in
  let env = fixture_env f env in
  with_child f ~timeout ?during (fun () ->
    exec_logged ~env ~log:(log_path f) command)

let run ?env ?timeout ?during ?(expect_exit = `Success) f args =
  (match expect_exit, invoke ?env ?timeout ?during f args with
  | `Success, Unix.WEXITED 0 | `Cancelled, WEXITED 130 -> ()
  | `Failure, WEXITED n when n > 0 && n <> 127 -> ()
  | _, WEXITED n -> fail "Unexpected exit code %d" n
  | _, (WSIGNALED n | WSTOPPED n) -> fail "Unexpected signal %d" n);
  let snapshot = snapshot f in
  (match expect_exit with
  | `Cancelled -> expect snapshot "status" (str "cancelled")
  | `Failure ->
    check
      (not (is "status" "success" snapshot))
      "Expected an unsuccessful report"
  | `Success -> ());
  snapshot

let rec archive src dst =
  mkdir dst;
  Array.iter
    (fun name ->
       if
         name <> "bin"
         && not (List.mem (Filename.extension name) [ ".lock"; ".tmp" ])
       then
         let src = src / name
         and dst = dst / name in
         if Sys.is_directory src then archive src dst else write dst (read src))
    (Sys.readdir src)

let with_fixture name body =
  let dir = Filename.temp_dir "nix-ci-build-test-" "" in
  let f =
    { dir
    ; report = dir / "report"
    ; summary = dir / "summary.md"
    ; config = []
    ; derivations = []
    ; jobs = []
    ; local = []
    ; cached = []
    ; invocation = 0
    ; process = None
    }
  in
  Fun.protect
    ~finally:(fun () -> remove dir)
    (fun () ->
       let bin = dir / "bin" in
       Unix.mkdir bin 0o700;
       let fake_tools = Unix.realpath Sys.argv.(2) in
       List.iter
         (fun name -> Unix.symlink fake_tools (bin / name))
         [ "nix"; "nix-store"; "nix-eval-jobs" ];
       Fun.protect
         ~finally:(fun () ->
           (* Reader-only tests write intentionally malformed JSONL. Only
              archive fixtures that actually invoked the CLI. *)
           if f.invocation > 0
           then
             match Sys.getenv_opt "NIX_CI_TEST_REPORTS" with
             | None | Some "" -> ()
             | Some root -> archive dir (root / ("test_" ^ name)))
         (fun () ->
            try body f with
            | exn ->
              let bt = Printexc.get_raw_backtrace () in
              if Sys.file_exists (log_path f)
              then Printf.eprintf "%s\n%!" (output f);
              Printexc.raise_with_backtrace exn bt))

let cache_diagnostics f =
  Sys.readdir (f.report / "logs")
  |> Array.to_list
  |> List.filter_map (fun name ->
    if
      String.starts_with ~prefix:"cache-query-" name
      && Filename.check_suffix name ".json"
    then Some ("logs" / name)
    else None)
