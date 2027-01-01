open Fixture

let fail_run f args = run f ~expect_exit:`Failure args

let root_failure s n =
  let failure = one (list "rootFailures" s) in
  expect failure "drvPath" (str n.drv);
  failure

(* The CLI can admit two requests concurrently. Check the first build of the
   first submitted request, regardless of which child the OS runs first. *)
let first_build f =
  let job = List.find (status "submitted") (reports f "job") in
  let request =
    List.find (has "args" (string "drvPath" job ^ "^*")) (commands f "build")
  in
  List.find
    (fun e -> member "pid" e = member "pid" request)
    (traces f "build_started")

let tests test =
  test "built_instead_of_downloaded_is_reported" (fun f ->
    let lib = node f "lib" in
    let app = root f "app" ~deps:[ lib ] in
    f.cached <- [ out lib ];
    set
      f
      "request_wait"
      (`Assoc [ "barrier", str "evict"; "reason", str "waiting" ]);
    let during () =
      wait_trace f "barrier_waiting" (is "name" "evict");
      change_state f (fun s -> replace s "remote" (`Assoc [ remote, `List [] ]));
      release f "evict"
    in
    let snapshot = run ~during f [ "--cache-refresh"; "0" ] in
    expect_built_once f [ lib; app ];
    expect
      snapshot
      "warnings"
      (strings [ "Nix built a planned download: " ^ lib.drv ]);
    expect (one (reports f "unexpected-build")) "drvPath" (str lib.drv));

  test "shared_dependency_is_built_once_and_reported_separately" (fun f ->
    let compiler = node f "shared-compiler" ~extra:[ "delay", `Float 0.08 ] in
    let a = root f "a" ~deps:[ compiler ] in
    let b = root f "b" ~deps:[ compiler ] in
    let s = run f [ "--jobs"; "2" ] in
    expect_built_once f [ compiler; a; b ];
    built (activity s compiler);
    includes (Json.to_string s ^ summary f) "shared-compiler";
    check (events f <> []) "Missing event stream");

  test "queue_rechecks_validity_after_other_work_completes" (fun f ->
    let triggers =
      List.init 5 (fun i ->
        root f (sprintf "a%d" i) ~extra:[ "delay", `Float 0.06 ])
    in
    let queued = root f "zzz" in
    List.iter
      (fun store ->
         let trigger =
           `Assoc
             [ "after_build", str (List.hd triggers).drv; "store", str store ]
         in
         set f "cache_after" (`Assoc [ out queued, trigger ]);
         let s = run f [] in
         check
           (member queued.drv (member "attempts" (state f)) = `Null)
           "Queued package was unnecessarily built";
         cached (job s "packages.zzz"))
      [ "local"; remote ]);

  test "transient_download_is_retried_and_then_succeeds" (fun f ->
    let source = node f "source" ~behavior:(Transient 1) in
    let app = root f "app" ~deps:[ source ] in
    let s = run f [ "--retries"; "2" ] in
    expect_attempts f [ source, 2; app, 1 ];
    built (job s "packages.app");
    includes (all_logs f) "504");

  test "transient_download_retry_limit_is_bounded" (fun f ->
    let source = root f "source" ~behavior:(Transient 99) in
    let s = fail_run f [ "--retries"; "1" ] in
    expect_attempts f [ source, 2 ];
    let failure = root_failure s source in
    check
      (List.mem (string "kind" failure) [ "download"; "fetch"; "network" ])
      "Expected a download failure");

  test "failure_is_grouped_once_and_independent_work_continues" (fun f ->
    let broken =
      node f "broken-compiler" ~behavior:Fail ~extra:[ "delay", `Float 0.2 ]
    in
    let names = [ "a"; "b"; "c" ] in
    List.iter (fun name -> ignore (root f name ~deps:[ broken ])) names;
    let independent = root f "independent" in
    let s = fail_run f [] in
    expect_built_once f [ broken; independent ];
    built (job s "packages.independent");
    let attrs = List.map (fun n -> "packages." ^ n) names in
    List.iter (fun attr -> expect (job s attr) "state" (str "blocked")) attrs;
    equal_paths (values "affected" (root_failure s broken)) attrs;
    check (reports f "retry" = []) "Retried deterministic compiler error");

  let cached_root ~alias ~unknown f =
    let compiler = node f "broken-compiler" ~behavior:Fail in
    ignore (root f "broken" ~deps:[ compiler ]);
    let hit =
      root
        f
        "cached"
        ~deps:[ compiler ]
        ~cache:Cached
        ~unknown:(if unknown then [ "out" ] else [])
    in
    if alias
    then add_job f hit ~attr:"legacyPackages.cachedAlias" ~cache:Cached
    else f.cached <- [ out hit ];
    let s =
      fail_run f (if alias || unknown then [ "--retries"; "0" ] else [])
    in
    cached (job s "packages.cached");
    expect (job s "packages.broken") "state" (str "blocked");
    let affected = strings [ "packages.broken" ] in
    expect (root_failure s compiler) "affected" affected;
    expect_built_once f [ compiler ];
    if unknown
    then
      (* Graph resolution supplies the output path before the store probe. *)
      expect (activity s compiler) "neededBy" affected;
    if alias
    then (
      (* The evaluator hit is trusted without querying either alias. *)
      cached (job s "legacyPackages.cachedAlias");
      let blocked =
        list "jobs" s
        |> List.filter (status "blocked")
        |> List.concat_map (values "attrs")
      in
      equal_paths blocked [ "packages.broken" ];
      check
        (not (List.exists (has "paths" (out hit)) (traces f "path_info")))
        "Unexpected query for an evaluator hit";
      let states = List.filter (by_drv hit) (reports f "job") in
      check
        (states <> [] && List.for_all (status "cached") states)
        "Cached alias changed state";
      expect
        (member "failure" (one (reports f "root-failure")))
        "affected"
        affected)
  in
  test
    "cached_root_bypasses_failed_input_and_is_not_reported_affected"
    (cached_root ~alias:false ~unknown:false);
  test
    "eval_cached_aliases_are_not_affected_without_store_metadata"
    (cached_root ~alias:true ~unknown:false);
  test
    "graph_resolved_cached_root_is_excluded_from_dependency_needed_by"
    (cached_root ~alias:false ~unknown:true);

  test "shared_dependency_priority_unlocks_more_roots_first" (fun f ->
    ignore (root f "a-lone");
    let shared = node f "shared" in
    List.iter
      (fun name -> ignore (root f name ~deps:[ shared ]))
      [ "b"; "c"; "d" ];
    ignore (run f []);
    expect (first_build f) "drv" (str shared.drv));

  test "history_prioritizes_the_longer_remaining_chain" (fun f ->
    let short = root f "a-short" in
    let long = root f "z-long" in
    let entry n seconds =
      `Assoc
        [ "drvPath", str n.drv
        ; "name", str n.name
        ; "system", system
        ; "buildSeconds", `Int seconds
        ]
    in
    ignore (run f (history f [ entry short 1; entry long 600 ]));
    expect (first_build f) "drv" (str long.drv));

  test "batch_reports_each_roots_actual_outcome" (fun f ->
    let common = node f "common" in
    let failed = root f "a-failed" ~deps:[ common ] ~behavior:Fail in
    let good = root f "b-good" ~deps:[ common ] in
    let s = fail_run f [ "--batch-size"; "2"; "--retries"; "0" ] in
    expect (job s "packages.a-failed") "state" (str "failed");
    built (job s "packages.b-good");
    check
      (List.exists
         (fun c ->
            has "args" (failed.drv ^ "^*") c && has "args" (good.drv ^ "^*") c)
         (commands f "build"))
      "Expected one build request containing both roots";
    expect_built_once f [ common; failed; good ]);

  test "mixed_batch_retries_only_transient_failure" (fun f ->
    let common = node f "common" in
    let compiler = root f "compiler" ~deps:[ common ] ~behavior:Fail in
    let source = root f "source" ~deps:[ common ] ~behavior:(Transient 1) in
    let s = fail_run f [ "--batch-size"; "2"; "--retries"; "2" ] in
    expect_attempts f [ common, 1; compiler, 1; source, 2 ];
    built (job s "packages.source");
    expect (job s "packages.compiler") "state" (str "failed");
    expect (root_failure s compiler) "kind" (str "build");
    expect (one (reports f "retry")) "drvs" (strings [ source.drv ]));

  test "abandoned_transient_input_does_not_block_independent_root" (fun f ->
    let compiler = node f "compiler" ~behavior:Fail in
    let source = node f "source" ~behavior:(Transient 1) in
    ignore (root f "a-broken" ~deps:[ compiler; source ]);
    let independent = root f "b-independent" ~deps:[ source ] in
    let s = fail_run f [ "--batch-size"; "1"; "--retries"; "2" ] in
    expect_attempts f [ compiler, 1; source, 2; independent, 1 ];
    expect (job s "packages.a-broken") "state" (str "blocked");
    built (job s "packages.b-independent");
    ignore (root_failure s compiler);
    check
      (reports f "retry" = [])
      "Independent root incorrectly treated as retry")
