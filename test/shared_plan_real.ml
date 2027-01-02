open Test_support
open Shared_fixture

let check_events report execution name status =
  expect execution "runId" (str "real-integration");
  expect execution "attemptId" (str name);
  check
    (number "finishedAt" execution >= number "startedAt" execution)
    "Invalid attempt timing";
  let identity e =
    List.iter
      (fun key -> expect e key (member key execution))
      [ "planId"; "runId"; "groupId"; "attemptId" ]
  in
  let trace = events (report / "execution-events.jsonl") in
  expect (List.hd trace) "type" (str "attempt_start");
  expect (last trace) "type" (str "attempt_finish");
  expect (last trace) "status" (str status);
  let elapsed = ref 0. in
  List.iteri
    (fun i e ->
       identity e;
       expect e "version" (`Int 1);
       expect e "sequence" (`Int (i + 1));
       check (number "elapsed" e >= !elapsed) "Non-monotonic attempt clock";
       elapsed := number "elapsed" e;
       if event "phase_finish" e || event "attempt_finish" e
       then check (number "durationSeconds" e >= 0.) "Negative duration")
    trace;
  let phases kind =
    List.filter (event kind) trace |> List.map (string "phase")
  in
  let started = phases "phase_start" in
  check (started = phases "phase_finish") "Unclosed orchestration phase";
  if status = "success"
  then
    check
      (started
      = [ "import_plan"
        ; "refresh_cache"
        ; "import_prerequisites"
        ; "build"
        ; "publish"
        ])
      "Incomplete worker trace";
  let engine = report / "events.jsonl" in
  if Sys.file_exists engine then List.iter identity (events engine)

let execute
      ?(status = "success")
      ?plan
      ?cache
      ?fallback
      ?env
      ?wrapper
      ?during
      f
      name
      group
  =
  let report = f.dir / "reports" / name in
  let success = status = "success" in
  let run env =
    let env =
      Array.append
        [| "NIX_CI_BUILD_RUN_ID=real-integration"
         ; "NIX_CI_BUILD_ATTEMPT_ID=" ^ name
        |]
        env
    in
    let reads = Option.value cache ~default:f.url :: Option.to_list fallback in
    let args =
      [ f.cli
      ; "--execute-plan"
      ; Option.value plan ~default:f.plan
      ; "--group"
      ; string "id" group
      ]
      @ List.concat_map (fun url -> [ "--copy-from"; url ]) reads
      @ [ "--copy-to"
        ; f.url
        ; "--report-dir"
        ; report
        ; "--jobs"
        ; "1"
        ; "--cache-refresh"
        ; "0"
        ; "--heartbeat"
        ; "0.1"
        ; "--retries"
        ; "0"
        ]
    in
    let _, record =
      command
        ?during
        ~timeout:(if status = "cancelled" then 15. else 120.)
        ~allow_failure:(not success)
        f.log
        env
        name
        args
    in
    if status = "cancelled"
    then expect record "exitCode" (`Int 130)
    else if not success
    then
      check (number "exitCode" record <> 0.) (name ^ " unexpectedly succeeded")
  in
  (match env with
  | Some env -> run env
  | None -> with_store ~worker:true ?wrapper f name run);
  let execution = read_json (report / "execution.json") in
  check_events report execution name status;
  if success
  then (
    let results = read_json (report / "results.json") in
    List.iter
      (fun data -> expect data "status" (str "success"))
      [ execution; results ];
    execution, results)
  else
    let error = report / "execution-error.json" in
    execution, if Sys.file_exists error then read_json error else execution

let reject ?cache ?plan f name group =
  execute ~status:"failed" ?cache ?plan f name group |> snd |> string "error"

let rec copy source dest =
  if Sys.is_directory source
  then (
    Unix.mkdir dest 0o700;
    Array.iter
      (fun file -> copy (source / file) (dest / file))
      (Sys.readdir source))
  else write dest (read source)

let narinfo f output =
  let hash = Filename.basename output |> String.split_on_char '-' |> List.hd in
  f.cache / (hash ^ ".narinfo")

let handoff f shared package published =
  (* Only the read mirror loses its archive. The write cache stays healthy. *)
  let mirror = f.dir / "read-mirror" in
  copy f.cache mirror;
  let cache = file_url mirror
  and output = List.hd (values "requiredPaths" package) in
  let url =
    read_lines (narinfo f output)
    |> List.find (String.starts_with ~prefix:"URL: ")
  in
  let archive = String.sub url 5 (String.length url - 5) in
  Sys.remove (mirror / archive);
  let baseline = builds f in
  let message = reject ~cache f "dangling-archive" shared in
  includes message "Published prerequisites";
  includes message "advertised";
  equal_paths (builds f) baseline;

  (* Restore on the first recorded miss, without racing a fixed delay. *)
  let name = "delayed-publication" in
  let logs = f.dir / "reports" / name / "logs" in
  let first = logs / "handoff-0-1.log" in
  let during process =
    wait_for process "first failed verification" (fun () ->
      Sys.file_exists first && contains (read first) "does not exist");
    copy (f.cache / archive) (mirror / archive)
  in
  let execution, _ = execute ~cache ~during f name shared in
  check (Sys.file_exists (logs / "handoff-0-2.log")) "No read visibility retry";
  equal_paths (values "published" execution) published;
  equal_paths (builds f) baseline;
  Sys.remove (mirror / archive);
  let execution, _ = execute ~cache ~fallback:f.url f "package-0" package in
  check
    (has "imported" output execution)
    "Consumer did not import from the healthy mirror"

let policy f system =
  let baseline = builds f
  and name = "non-substitutable-consumer" in
  let sets = f.dir / "no-substitute-sets.json" in
  write_sets ~system sets f.source [ "no-substitute", "noSubstitute" ];
  let plan name =
    with_store f name (fun env ->
      let dir = f.dir / name in
      let manifest = make_plan f env name sets dir in
      let group = one (groups manifest) in
      expect group "kind" (str "package");
      dir, group, manifest)
  in
  let dir, group, _ = plan "no-substitute-plan" in
  equal_paths (builds f) baseline;
  let run ?env label state expected =
    let execution, results =
      execute ~plan:dir ?env f ("no-substitute-" ^ label) group
    in
    equal_paths (builds f) expected;
    expect (one (list "jobs" results)) "state" (str state);
    execution
  in
  let execution = run "cold" "built" (name :: baseline) in
  let published = one (values "published" execution) in
  let expected = name :: name :: baseline in
  (* Exercise the Actions installer default and a second run in that same
     store. *)
  with_store
    ~worker:true
    ~config:[ "always-allow-substitutes = true" ]
    f
    "no-substitute-remote-hit"
    (fun env ->
       ignore (run ~env "remote-hit" "built" expected);
       ignore (run ~env "local-hit" "cached" expected));
  let _, cached, manifest = plan "no-substitute-cached-plan" in
  check (Json.equal cached group) "Remote hit changed non-substitutable group";
  check
    (has "cachedPaths" published manifest)
    "Replan did not observe a remote hit";
  equal_paths (builds f) expected

let tamper f package =
  let dir = f.dir / "tampered-plan" in
  copy f.plan dir;
  let path = dir / "execution-plan.json" in
  let set obj key value =
    `Assoc ((key, value) :: List.remove_assoc key (J.to_assoc obj))
  in
  let data = read_json path in
  let alter g =
    if is "id" (string "id" package) g
    then set g "requiredPaths" (`List [])
    else g
  in
  let modified =
    set (member "plan" data) "groups" (`List (List.map alter (groups data)))
  in
  write_json path (set data "plan" modified);
  let error = reject ~plan:dir f "tampered-boundary" package in
  check
    (contains error "ownership"
    || contains (String.lowercase_ascii error) "required")
    "Tampered boundary did not fail plan validation"

let cached_jobs results =
  let jobs = list "jobs" results in
  check
    (jobs <> [] && List.for_all (status "cached") jobs)
    "Expected cached worker roots"

let refresh f manifest shared native =
  let outputs drv = member "graph" manifest |> member drv |> member "outputs" in
  let compiler = outputs (one (values "members" shared)) in
  let paths = J.to_assoc compiler |> List.map (fun (_, v) -> J.to_string v) in
  let root = one (list "roots" native) |> string "drvPath" in
  let native_info = narinfo f (string "out" (outputs root)) in
  (* A cached root and then a cached private branch must each prune the
     compiler. *)
  let hide path =
    let metadata = narinfo f path in
    let data = read metadata in
    Sys.remove metadata;
    fun () -> write metadata data
  in
  let restore = List.map hide paths in
  let name = "cached-root-obsolete-boundary" in
  let execution, results = execute f name native in
  equal_paths (builds f) expected;
  check
    (list "plannedPrerequisites" execution <> [])
    "Missing original prerequisites";
  expect execution "requiredPrerequisites" (`List []);
  expect execution "imported" (`List []);
  cached_jobs results;
  List.iter
    (fun path ->
       check
         (not
            (Sys.file_exists
               (f.dir / "workers" / name / "store" / Filename.basename path)))
         "Cached-root worker materialized a compiler")
    paths;
  Sys.remove native_info;
  let execution, _ = execute f "cached-intermediate-obsolete-boundary" native in
  let expected = "native-consumer" :: expected in
  equal_paths (builds f) expected;
  expect execution "requiredPrerequisites" (`List []);
  let imports = values "imported" execution in
  check
    (imports <> []
    && not (List.exists (fun path -> List.mem path paths) imports))
    "Expected the private cache cut without its compiler";
  expect execution "refreshedBuilds" (strings [ root ]);
  List.iter (fun fn -> fn ()) restore;

  (* A cached out cannot satisfy the cross consumer's missing dev output. *)
  Sys.remove (narinfo f (string "dev" compiler));
  let execution, _ = execute f "shared-missing-selected-output" shared in
  let expected = "opaque-shared-tool" :: expected in
  equal_paths (builds f) expected;
  equal_paths (values "published" execution) paths;
  expect execution "refreshedBuilds" (member "members" shared);
  native_info, expected

let dispatch f native metadata expected =
  (* Intercept the engine's version check after the worker has refreshed its
     plan. *)
  let intercept name body =
    wrapper
      f
      name
      (sprintf
         "if [ \"$#\" -eq 1 ] && [ \"$1\" = \"--version\" ]; then\n%s\nfi"
         body)
  in
  let race = intercept "race-bin" ("/bin/rm -f " ^ Filename.quote metadata) in
  let saved = read metadata in
  let name = "root-cache-dispatch-race" in
  let execution, _ = execute ~wrapper:race ~status:"failed" f name native in
  write metadata saved;
  equal_paths (builds f) expected;
  expect execution "requiredPrerequisites" (`List []);
  includes
    (read (f.dir / "reports" / name / "results.json"))
    "Refusing to build another group's dependencies";
  let checkpoint = f.dir / "cancellation-checkpoint" in
  let cancel =
    intercept
      "cancel-bin"
      (sprintf ": > %s\nexec /bin/sleep 30" (Filename.quote checkpoint))
  in
  let during p =
    wait_for p "cancellation checkpoint" (fun () -> Sys.file_exists checkpoint);
    Unix.kill p.pid Sys.sigterm
  in
  let execution, _ =
    execute
      ~wrapper:cancel
      ~status:"cancelled"
      ~during
      f
      "cancelled-worker"
      native
  in
  expect execution "status" (str "cancelled");
  equal_paths (builds f) expected

let scenario f =
  let system, manifest = prepare ~github:true f (fixture ()) in
  let shared = List.filter (kind "shared") (groups manifest) |> one in
  let packages = List.filter (kind "package") (groups manifest) in
  check (List.length packages = 2) "Expected two package groups";
  let first = List.hd packages
  and second = last packages in
  ignore (one (list "members" shared));
  equal_paths (values "outputs" (one (list "roots" shared))) [ "dev"; "out" ];
  List.iter
    (fun p -> expect p "needs" (strings [ string "id" shared ]))
    packages;
  let matrices =
    [ "matrix-shared.json", [ shared ]; "matrix-packages.json", packages ]
  in
  List.iter
    (fun (file, groups) ->
       let entries = list "include" (read_json (f.plan / file)) in
       equal_paths (List.map (string "group") entries) (ids groups))
    matrices;
  includes (read (f.dir / "github-output")) "has-shared=true";
  check
    (Sys.file_exists (f.plan / "store" / "nix-cache-info"))
    "Missing derivation bundle";

  includes (reject f "premature-package" first) "Prerequisites";
  equal_paths (builds f) [];
  tamper f first;
  equal_paths (builds f) [];
  let execution, _ = execute f "shared" shared in
  equal_paths (builds f) [ "opaque-shared-tool" ];
  let published = values "published" execution in
  check (List.length published = 2) "Expected two published compiler outputs";
  handoff f shared first published;
  let execution, _ = execute f "package-1" second in
  check (list "imported" execution <> []) "Missing compiler import";
  equal_paths (builds f) expected;
  List.iteri
    (fun i group ->
       let execution, results = execute f (sprintf "cached-rerun-%d" i) group in
       equal_paths (builds f) expected;
       expect execution "imported" (`List []);
       cached_jobs results)
    (shared :: packages);

  let native =
    List.find (fun p -> values "consumers" p = [ "native" ]) packages
  in
  let metadata, expected = refresh f manifest shared native in
  dispatch f native metadata expected;
  let empty = cache ~store:f.store (f.dir / "missing-cache") in
  includes
    (reject ~cache:(file_url empty) f "missing-boundary" second)
    "Prerequisites";
  equal_paths (builds f) expected;
  with_store
    ~config:[ "substituters = " ^ f.url ]
    f
    "cached-planner"
    (fun env ->
       let plan = f.dir / "cached-plan" in
       let manifest =
         make_plan f env "cached-plan" (f.dir / "sets.json") plan
       in
       check (groups manifest = []) "Warm plan still has work";
       List.iter
         (fun (file, _) ->
            expect (read_json (plan / file)) "include" (`List []))
         matrices);
  (* The configured cache is warm, but the only cache the workers can read is
     empty. Do not use evaluator hits from the other cache. *)
  with_store
    ~config:[ "substituters = " ^ f.url ]
    f
    "other-planner"
    (fun env ->
       let manifest =
         make_plan
           { f with url = file_url empty }
           env
           "other-plan"
           (f.dir / "sets.json")
           (f.dir / "other-plan")
       in
       check
         (list "cachedPaths" manifest = [])
         "Used a cache outside --copy-from";
       check
         (List.length (groups manifest) = 3)
         "Missing owners for cold workers");
  equal_paths (builds f) expected;
  policy f system;
  [ "system", str system
  ; "builders", counts (builds f)
  ; "sharedGroups", `Int 1
  ; "packageGroups", `Int 2
  ; "nonSubstitutableRootBuilds", `Int 2
  ; "obsoletePrerequisiteChecks", `Int 2
  ; "selectedOutputChecks", `Int 1
  ; "dispatchRaceChecks", `Int 1
  ; "cacheHandoffChecks", `Int 3
  ; "cancellationChecks", `Int 1
  ; "isolatedStores", `Int (Array.length (Sys.readdir (f.dir / "workers")))
  ]

let () = main scenario
