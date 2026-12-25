(* Opt-in tests against a local Nix store. This fixture uses the host shell and
   disables sandboxing for its subprocesses only. *)
open Test_support

type fixture =
  { dir : string
  ; cli : string
  ; run_id : string
  ; gate : string
  ; started : string
  ; built : string
  ; mutable command : int
  }

let file_uri path =
  let uri = Buffer.create (String.length path) in
  Buffer.add_string uri "file://";
  String.iter
    (function
      | ('a' .. 'z' | 'A' .. 'Z' | '0' .. '9' | '/' | '-' | '_' | '.' | '~') as
        c ->
        Buffer.add_char uri c
      | c -> Printf.bprintf uri "%%%02X" (Char.code c))
    path;
  Buffer.contents uri

let nix_env extra =
  let config =
    String.concat
      "\n"
      ([ Option.value ~default:"" (Sys.getenv_opt "NIX_CONFIG")
       ; "experimental-features = nix-command flakes"
       ; "sandbox = false"
       ; "access-tokens ="
       ; "substituters ="
       ]
      @ extra
      @ [ "" ])
  in
  let unset = function
    | "GITHUB_ACTIONS" | "GITHUB_STEP_SUMMARY" -> true
    | _ -> false
  in
  environment ~unset [ "NIX_CONFIG", config ]

let command f ?log ?(config = []) ?(during = ignore) ?(timeout = 300.) args =
  let log =
    match log with
    | Some name -> f.dir / name
    | None ->
      f.command <- f.command + 1;
      f.dir / sprintf "command-%02d.log" f.command
  in
  let env = nix_env config in
  let status =
    with_process ~timeout ~during (fun () -> exec_logged ~env ~log args)
  in
  status, log

let run f ?log ?config ?during ?timeout ?(expected = 0) args =
  let status, log = command f ?log ?config ?during ?timeout args in
  let output = read log in
  (if status <> Unix.WEXITED expected
   then
     let reason =
       match status with
       | Unix.WEXITED n -> sprintf "exit %d" n
       | WSIGNALED n | WSTOPPED n -> sprintf "signal %d" n
     in
     fail
       "%s returned %s (expected %d). See %s\n%s"
       (String.concat " " args)
       reason
       expected
       log
       output);
  output

let valid f path =
  match command f [ "nix"; "path-info"; path ] with
  | WEXITED 0, _ -> true
  | WEXITED 1, _ -> false
  | _, log -> fail "nix path-info failed, see %s" log

(* Only remove store paths produced by this run's generated fixture. *)
let delete f paths =
  List.iter
    (fun path ->
       let name = Filename.basename path in
       if
         Filename.dirname path <> "/nix/store"
         || (not (contains name "-nix-ci-build-real-"))
         || not (contains name ("-" ^ f.run_id))
       then fail "Unexpected fixture output %S" path)
    paths;
  ignore (run f ("nix-store" :: "--delete" :: paths))

let outputs f flake =
  run
    f
    [ "nix"
    ; "eval"
    ; "--json"
    ; flake
    ; "--apply"
    ; "packages: builtins.mapAttrs (_: p: builtins.listToAttrs (map (name: { \
       inherit name; value = p.${name}.outPath; }) p.outputs)) packages"
    ]
  |> Json.from_string

let cli f report flake =
  [ f.cli
  ; "--flake"
  ; flake
  ; "--report-dir"
  ; report
  ; "--output"
  ; report / "summary.md"
  ; "--jobs"
  ; "1"
  ]

let results report =
  let snapshot = Json.from_file (report / "results.json") in
  let events =
    In_channel.with_open_bin (report / "events.jsonl") (fun input ->
      In_channel.input_lines input |> List.map Json.from_string)
  in
  expect snapshot "schemaVersion" (`Int 1);
  snapshot, events

let build f ?expected name flake args =
  let report = f.dir / name in
  ignore
    (run f ?expected (cli f report flake @ [ "--heartbeat"; "0.2" ] @ args));
  fst (results report)

let wait process description ready =
  until ~timeout:60. description (fun () ->
    if ready ()
    then Some ()
    else if poll process <> None
    then fail "Process exited before %s" description
    else None)

let release gate =
  try
    let fd = Unix.openfile gate [ O_WRONLY; O_NONBLOCK; O_CLOEXEC ] 0 in
    let signal = Sys.signal Sys.sigpipe Sys.Signal_ignore in
    Fun.protect
      ~finally:(fun () ->
        Sys.set_signal Sys.sigpipe signal;
        Unix.close fd)
      (fun () -> Unix.single_write_substring fd "\n" 0 1 = 1)
  with
  | Unix.Unix_error ((ENXIO | EPIPE), _, _) -> false

let gated f ?config ~log args action =
  let during process =
    try
      wait process "the gated input to start" (fun () -> read f.started <> "");
      action process;
      wait process "the FIFO reader" (fun () -> release f.gate)
    with
    | exn ->
      (* Release the builder even when an assertion fails mid-build. *)
      ignore (release f.gate);
      raise exn
  in
  ignore (run f ?config ~during ~log ~timeout:60. args)

let stage f staging paths =
  let dir = Filename.temp_dir "nix-ci-build-key-" "" in
  Fun.protect
    ~finally:(fun () -> remove dir)
    (fun () ->
       let secret = dir / "secret"
       and public = f.dir / "reuse-cache-public-key" in
       ignore
         (run
            f
            [ "nix-store"
            ; "--generate-binary-cache-key"
            ; "nix-ci-real-" ^ f.run_id
            ; secret
            ; public
            ]);
       ignore (run f ([ "nix"; "store"; "sign"; "--key-file"; secret ] @ paths));
       ignore (run f ([ "nix"; "copy"; "--to"; file_uri staging ] @ paths));
       String.trim (read public))

let opportunistic_reuse f flake =
  let packages = outputs f (flake "reusePreparation") in
  let dependency = member "reuseMulti" packages in
  equal_paths (J.keys dependency) [ "out"; "dev" ];
  let paths = J.values dependency |> List.map J.to_string in
  let staging = f.dir / "reuse-staging-cache" in
  let public = f.dir / "reuse-published-cache" in
  mkdir staging;
  (* Initialize an empty cache as the test user before the daemon queries it. *)
  mkdir (public / "nar");
  write
    (public / "nix-cache-info")
    "StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 40\n";
  gated
    f
    ~log:"reuse-producer.log"
    [ "nix"; "build"; "--no-link"; flake "reusePreparation" ^ ".reuseMulti^*" ]
    ignore;
  check (read f.built = "built\n") "Expected one dependency build";
  let public_key = stage f staging paths in
  delete f (string "out" (member "reuseGate" packages) :: paths);
  List.iter (fun path -> check (not (Sys.file_exists path)) path) paths;
  write f.started "";
  write f.built "";
  let config =
    [ "substituters = " ^ file_uri public
    ; "extra-trusted-public-keys = " ^ public_key
    ]
  in
  let report = f.dir / "opportunistic-reuse" in
  gated
    f
    ~config
    ~log:"reuse-consumer.log"
    (cli f report (flake "reuse")
    @ [ "--heartbeat"; "0.1"; "--cache-refresh"; "0.05" ])
    (fun process ->
       check (read f.built = "") "Dependency started before its input finished";
       (* Publish after the first substitution miss, while Nix waits for the
          input. Both outputs must be valid before we release it. *)
       ignore
         (run
            f
            ([ "nix"
             ; "copy"
             ; "--from"
             ; file_uri staging
             ; "--to"
             ; file_uri public
             ]
            @ paths));
       wait process "all dependency outputs" (fun () ->
         List.for_all Sys.file_exists paths);
       List.iter (fun path -> check (valid f path) path) paths);
  let snapshot, events = results report in
  expect snapshot "status" (str "success");
  check (read f.built = "") "Imported dependency was rebuilt";
  let reuse name = contains name "-reuse-multi-" in
  let started =
    events
    |> List.filter (fun e ->
      event "cache-import-start" e && reuse (string "drvPath" e))
    |> one
  in
  equal_paths (values "paths" started) paths;
  let completed =
    events
    |> List.filter (fun e ->
      event "cache-import-finished" e
      && is "drvPath" (string "drvPath" started) e)
    |> one
  in
  expect completed "state" (str "imported");
  List.iter
    (fun drv ->
       if reuse (string "name" drv)
       then
         match member "buildSeconds" drv with
         | `Null -> ()
         | seconds ->
           check
             (J.to_number seconds = 0.)
             "Unexpected build time for imported dependency")
    (list "derivations" snapshot)

let tests f =
  let system =
    run
      f
      [ "nix"; "eval"; "--impure"; "--raw"; "--expr"; "builtins.currentSystem" ]
    |> String.trim
  in
  (* The fixture might be in a checkout but is never a tracked flake. *)
  let flake name =
    sprintf "path:%s#legacyPackages.%s.%s" (f.dir / "fixture") system name
  in
  let cache = f.dir / "cache" in
  mkdir cache;
  let upload = [ "--copy-to"; file_uri cache ] in
  let in_cache path =
    ignore (run f [ "nix"; "path-info"; "--store"; file_uri cache; path ])
  in
  let success = build f "success" (flake "success") upload in
  expect success "status" (str "success");
  check (List.length (list "jobs" success) = 3) "Expected three jobs";
  List.iter (check_state [ "built" ]) (list "jobs" success);
  let shared =
    list "derivations" success
    |> List.filter (fun drv -> contains (string "name" drv) "-shared-")
    |> one
  in
  expect shared "state" (str "built");
  check (List.length (list "neededBy" shared) = 2) "Expected two dependents";
  let packages = outputs f (flake "success") in
  equal_paths (J.keys (member "multi" packages)) [ "out"; "dev" ];
  List.iter
    (fun path ->
       let path = J.to_string path in
       check (valid f path) path;
       in_cache path)
    (List.concat_map J.values (J.values packages));
  List.iter (check_state [ "uploaded" ]) (list "uploads" success);
  let cached = build f "cached" (flake "success") [] in
  List.iter (check_state [ "cached" ]) (list "jobs" cached);
  expect cached "derivations" (`List []);
  let failure = build f ~expected:1 "failure" (flake "failure") [] in
  expect failure "status" (str "failed");
  let root = one (list "rootFailures" failure) in
  check (List.length (list "affected" root) = 2) "Expected two affected jobs";
  List.iter
    (fun (attr, state) -> expect (job failure attr) "state" (str state))
    [ "broken", "failed"; "blocked", "blocked"; "independent", "built" ];
  let prep = member "dependencyMulti" (outputs f (flake "preparation")) in
  let dev = string "dev" prep
  and out = string "out" prep in
  ignore
    (run
       f
       [ "nix"
       ; "build"
       ; "--no-link"
       ; flake "preparation" ^ ".dependencyMulti^*"
       ]);
  check (valid f out && valid f dev) "Missing dependency outputs";
  delete f [ dev ];
  check (not (valid f dev)) "Could not remove unused output";
  let dependency = build f "dependency-cache" (flake "cache") upload in
  expect dependency "status" (str "success");
  check (not (valid f dev)) "Uploading a dependency rebuilt its unused output";
  in_cache out;
  opportunistic_reuse f flake;
  let invalid = f.dir / "not-a-directory" in
  write invalid "cache uploads must fail here\n";
  let failed =
    build
      f
      "upload-failure"
      (flake "uploadFailure")
      [ "--copy-to"; file_uri (invalid / "cache"); "--retries"; "0" ]
  in
  expect failed "status" (str "success");
  expect failed "rootFailures" (`List []);
  check
    (List.exists (status "failed") (list "uploads" failed))
    "Expected an upload failure";
  List.iter (check_state [ "cached"; "built" ]) (list "jobs" failed);
  let plan =
    build
      f
      "plan"
      (flake "success")
      [ "--dry-run"; "--compare"; f.dir / "success" / "results.json" ]
  in
  expect plan "status" (str "planned");
  expect plan "uploads" (`List []);
  expect plan "derivations" (`List []);
  check (member "planDiff" plan <> `Null) "Missing plan comparison";
  let explained = build f "explain" (flake "success") [ "--explain"; "left" ] in
  expect explained "status" (str "planned");
  check
    (Sys.file_exists (f.dir / "explain" / "explanation.json"))
    "Missing explanation"

let setup f =
  (* The build user needs the FIFO and markers, even when the reports are
     private. Only these three files are writable by the builder. *)
  Unix.mkfifo f.gate 0o600;
  write f.started "";
  write f.built "";
  List.iter (fun path -> Unix.chmod path 0o666) [ f.gate; f.started; f.built ];
  let fixture = f.dir / "fixture" in
  mkdir fixture;
  let substitute token value =
    Str.global_replace (Str.regexp_string token) value
  in
  read ("test" / "real" / "flake.nix")
  |> substitute "FIXTURE_RUN_ID" f.run_id
  |> substitute "FIXTURE_REUSE_GATE" f.gate
  |> substitute "FIXTURE_REUSE_STARTED" f.started
  |> substitute "FIXTURE_REUSE_BUILT" f.built
  |> write (fixture / "flake.nix")

let () =
  Printexc.record_backtrace true;
  let cli, dir =
    match Array.to_list Sys.argv with
    | [ _; cli; dir ] -> cli, dir
    | [ _; cli ] -> cli, Filename.temp_dir "nix-ci-build-real-" ""
    | _ ->
      failwith "usage: real_test.exe PATH_TO_NIX_CI_BUILD [OUTPUT_DIRECTORY]"
  in
  Unix.access cli [ X_OK ];
  mkdir dir;
  let controls = Filename.temp_dir ~temp_dir:"/tmp" "nix-ci-build-gates-" "" in
  Fun.protect
    ~finally:(fun () -> remove controls)
    (fun () ->
       Unix.chmod controls 0o711;
       let run_id =
         Digest.to_hex
           (Digest.string (sprintf "%s-%f" controls (Unix.gettimeofday ())))
       in
       let f =
         { cli = Unix.realpath cli
         ; dir = Unix.realpath dir
         ; run_id
         ; gate = controls / "gate.fifo"
         ; started = controls / "gate-started"
         ; built = controls / "dependency-built"
         ; command = 0
         }
       in
       Printf.printf "Real Nix integration reports in %s\n%!" f.dir;
       setup f;
       tests f;
       print_endline "Real Nix integration tests passed")
