open Fixture

let refresh = [ "--cache-refresh"; "0.05" ]
let imports = list "cacheReuse"
let import snapshot n = find "drvPath" n.drv (imports snapshot)

let waiting f ?outputs ?barrier ?(extra = []) ?(others = []) name =
  let blocker = node f "blocker" ~barrier:"blocker" in
  let target = node f name ~deps:[ blocker ] ?outputs ?barrier ~extra in
  let app = root f "app" ~deps:(target :: others) in
  blocker, target, app

(* Hold the build at an input until the cache follower reaches the desired
   state. The original Nix request already missed its substitute. *)
let follow ?(args = []) f blocker body =
  let during () =
    ignore (wait_for_build f blocker);
    body ();
    release f "blocker"
  in
  run ~timeout:15. ~during f (refresh @ args)

let wait_import f node result =
  observe_snapshot f (fun s ->
    List.exists (fun e -> by_drv node e && status result e) (imports s))

let wait_failures f target attempts =
  (* The fixture can record a failed copy before its process exits. Wait for the
     CLI's event so releasing the blocker won't cancel it. *)
  wait f "completed import failures" (fun () ->
    count
      (fun e -> by_drv target e && status "failed" e)
      (reports f "cache-import-finished")
    >= attempts)

let wait_queries f path n =
  let queries () =
    count
      (fun e -> is "store" remote e && has "paths" path e)
      (traces f "path_info")
  in
  let before = queries () in
  wait f ("cache queries for " ^ path) (fun () -> queries () >= before + n)

let wait_barrier f name = wait_trace f "barrier_waiting" (is "name" name)
let wait_import_start f n = wait_trace f "import_started" (has "paths" (out n))
let hangs = `Assoc [ "behavior", str "hang_before_lock" ]
let no_roots s = expect s "rootFailures" (`List [])

let tests test =
  test
    "cache_reuse_imports_dependency_published_during_running_request"
    (fun f ->
       set f "path_info_missing_output" (str "none");
       let blocker, target, app = waiting f "source.patch?full_index=1" in
       let s =
         follow f blocker (fun () ->
           check
             (List.exists (is "drv" target.drv) (traces f "substitution_miss"))
             "Nix did not already miss this substitute";
           wait_trace f "validity_query" (fun e ->
             is "store" remote e
             && member "fresh" e = `Bool true
             && has "paths" (out target) e);
           publish f [ out target ];
           ignore (wait_import f target "imported"))
       in
       expect_built_once f [ blocker; app ];
       expect (state f) "imported" (strings [ out target ]);
       let entry = import s target in
       expect entry "paths" (strings [ out target ]);
       expect entry "neededBy" (strings [ "packages.app" ]);
       let copy =
         commands f "copy" |> List.filter (has "args" "--from") |> one
       in
       check (has "args" "--stdin" copy) "Expected copy paths on stdin";
       let fresh = has "rawArgs" "narinfo-cache-negative-ttl" in
       check (fresh copy) "Copy did not bypass stale negative entries";
       check
         (List.exists
            (fun c ->
               is "tool" "nix-store" c && has "args" "--store" c && fresh c)
            (traces f "command"))
         "No fresh remote validity probe";
       expect s "warnings" (`List []);
       List.iter
         (fun name -> check (reports f name <> []) name)
         [ "cache-import-start"; "cache-import-finished" ];
       safe_logs f s);

  test "cache_reuse_only_imports_cached_roots_needed_by_active_work" (fun f ->
    let blocker = node f "blocker" ~barrier:"blocker" in
    let target = root f "cached-target" ~deps:[ blocker ] ~cache:Cached in
    let unused = node f "unused-dependency" ~behavior:Fail in
    (* Resolving this unknown path discovers a branch that is unreachable once
       the cached root has been verified. *)
    let skipped =
      root
        f
        "skipped"
        ~deps:[ unused ]
        ~references:[]
        ~cache:Cached
        ~unknown:[ "out" ]
    in
    f.cached <- [ out skipped ];
    let witness = node f "waiting-witness" in
    let app = root f "app" ~deps:[ target; witness ] in
    let check_cached s =
      List.iter
        (fun attr -> cached (job s attr))
        [ "packages.cached-target"; "packages.skipped" ]
    in
    let s =
      follow f blocker (fun () ->
        let unused_probes () =
          count (has "paths" (out unused)) (traces f "path_info")
        in
        let before = unused_probes () in
        publish f [ out target; out unused ];
        let held = wait_import f target "imported" in
        check_cached held;
        expect (import held target) "neededBy" (strings [ "packages.app" ]);
        wait_queries f (out witness) 2;
        check (unused_probes () = before) "Unneeded branch was polled";
        expect (state f) "import_attempts" (`Int 1))
    in
    expect_built_once f [ blocker; witness; app ];
    expect (state f) "imported" (strings [ out target ]);
    expect (one (imports s)) "drvPath" (str target.drv);
    check_cached s;
    built (job s "packages.app");
    let graph = one (traces f "derivation_query") in
    equal_paths (values "roots" graph) [ app.drv; skipped.drv ];
    check (has "returned" unused.drv graph) "Unused branch missing from graph");

  test "cache_reuse_waits_for_every_output_before_importing" (fun f ->
    let blocker, target, app = waiting f ~outputs:[ "out"; "dev" ] "target" in
    let dev = List.assoc "dev" target.outputs in
    ignore
      (follow f blocker (fun () ->
         publish f [ out target ];
         wait_queries f dev 1;
         expect (state f) "import_attempts" (`Int 0);
         publish f [ dev ];
         ignore (wait_import f target "imported")));
    expect_built_once f [ blocker; app ];
    equal_paths (values "imported" (state f)) (outputs target);
    equal_paths
      (values "paths" (one (traces f "import_started")))
      (outputs target));

  let active_case ~download f =
    let active =
      if download
      then node f "downloading" ~extra:[ "download_barrier", str "download" ]
      else node f "active" ~barrier:"active"
    in
    let witness = node f "waiting-witness" in
    ignore (root f "app" ~deps:[ active; witness ]);
    if download then f.cached <- [ out active ];
    let during () =
      if download
      then
        ignore
          (observe_snapshot f (fun s ->
             List.exists
               (fun e -> by_drv active e && status "downloading" e)
               (list "derivations" s)))
      else (
        ignore (wait_for_build f active);
        publish f [ out active ]);
      wait_queries f (out witness) 2;
      expect (state f) "import_attempts" (`Int 0);
      release f (if download then "download" else "active")
    in
    let s = run ~during f refresh in
    let attempts = member "attempts" (state f) in
    if download
    then check (member active.drv attempts = `Null) "Downloaded path was built"
    else expect attempts active.drv (`Int 1);
    check
      (not (List.exists (by_drv active) (imports s)))
      "Active path was imported"
  in
  test "cache_reuse_skips_an_active_local_build" (active_case ~download:false);
  test "cache_reuse_skips_an_active_nix_download" (active_case ~download:true);

  test "cache_reuse_import_failures_back_off_without_failing_build" (fun f ->
    let witness = node f "waiting-witness" in
    let blocker, target, app = waiting f ~others:[ witness ] "target" in
    set
      f
      "import"
      (`Assoc
          [ "behavior", str "fail"
          ; "error", str "error: Connection timed out importing fixture output"
          ]);
    let s =
      follow f blocker (fun () ->
        publish f [ out target ];
        wait_failures f target 3;
        (* The follower still runs after exhausting this target's budget. *)
        wait_queries f (out witness) 1)
    in
    expect (state f) "import_attempts" (`Int 3);
    expect_built_once f [ blocker; target; witness; app ];
    no_roots s;
    includes (String.concat "\n" (values "warnings" s)) "timed out";
    expect (import s target) "state" (str "failed");
    match List.map (number "time") (reports f "cache-import-start") with
    | [ a; b; c ] ->
      check (b -. a >= 0.05 && c -. b >= 0.1) "Retries did not back off"
    | _ -> failwith "Expected three attempts");

  test "cache_reuse_respects_disabled_substitution" (fun f ->
    let witness = node f "waiting-witness" in
    let extra = [ "env", `Assoc [ "allowSubstitutes", str "" ] ] in
    let blocker, target, app = waiting f ~others:[ witness ] ~extra "target" in
    let s =
      follow f blocker (fun () ->
        publish f [ out target ];
        wait_queries f (out witness) 2;
        expect (state f) "import_attempts" (`Int 0))
    in
    expect_built_once f [ blocker; target; witness; app ];
    check
      (not (List.exists (by_drv target) (imports s)))
      "Disabled substitute was imported");

  test
    "cache_reuse_multiple_sources_preserve_backoff_and_attempt_logs"
    (fun f ->
       let witness = node f "waiting-witness" in
       let blocker, target, app = waiting f ~others:[ witness ] "target" in
       let middle = "https://middle-cache.fixture.invalid" in
       let last = "https://last-cache.fixture.invalid" in
       set f "substituters" (strings [ remote; middle; last ]);
       set
         f
         "import"
         (`Assoc [ "behavior", str "fail"; "tag_attempts", `Bool true ]);
       (* Only block the middle query if this poll saw the first cache hit. *)
       let hit = `Assoc [ "store", str remote; "path", str (out target) ] in
       set
         f
         "query_barriers"
         (`Assoc
             [ ( middle
               , `Assoc [ "name", str "middle-cache"; "after_cache_hit", hit ] )
             ]);
       let s =
         follow f blocker (fun () ->
           publish f [ out target ];
           publish f ~store:last [ out target ];
           wait_barrier f "middle-cache";
           wait_failures f target 1;
           (* A failure while the middle source is blocked must not trigger
              another copy from the last source in this same pass. *)
           release f "middle-cache";
           wait_failures f target 3)
       in
       expect (state f) "import_attempts" (`Int 3);
       expect_built_once f [ blocker; target; witness; app ];
       no_roots s;
       let started = ref false in
       List.iter
         (fun e ->
            if event "cache-refresh" e
            then started := false
            else if event "cache-import-start" e && by_drv target e
            then (
              check (not !started) "Multiple imports in one refresh";
              started := true))
         (events f);
       let attempts phase = List.filter (by_drv target) (reports f phase) in
       let starts =
         List.map (string "logPath") (attempts "cache-import-start")
       in
       let finishes = attempts "cache-import-finished" in
       check (List.length starts = 3) "Expected three imports";
       distinct starts;
       equal_paths starts (List.map (string "logPath") finishes);
       List.iteri
         (fun i path ->
            expect (find "logPath" path finishes) "state" (str "failed");
            includes (read (f.report / path)) (sprintf "attempt %d" (i + 1)))
         starts);

  test "cache_reuse_rejects_invalid_refresh_intervals" (fun f ->
    ignore (root f "app");
    List.iter
      (fun value ->
         (match invoke f [ "--cache-refresh=" ^ value ] with
         | Unix.WEXITED n when n <> 0 -> ()
         | _ -> fail "Expected --cache-refresh=%s to fail" value);
         includes (output f) "cache-refresh";
         no_commands f [ "build" ])
      [ "-1"; "nan" ]);

  test "cache_reuse_is_disabled_explicitly_and_for_dry_runs" (fun f ->
    let blocker, target, app = waiting f "target" in
    let during () =
      ignore (wait_for_build f blocker);
      publish f [ out target ];
      release f "blocker"
    in
    no_reuse f (run ~during f [ "--cache-refresh"; "0" ]);
    expect_built_once f [ blocker; target; app ];
    no_reuse f (run f ("--dry-run" :: refresh));
    expect (state f) "import_attempts" (`Int 0));

  test "cache_reuse_cancels_import_when_local_build_starts" (fun f ->
    let blocker, target, app = waiting f ~barrier:"target" "target" in
    set f "import" hangs;
    let during () =
      ignore (wait_for_build f blocker);
      publish f [ out target ];
      wait_import_start f target;
      release f "blocker";
      ignore (wait_for_build f target);
      ignore (wait_import f target "cancelled");
      check
        (member app.drv (member "attempts" (state f)) = `Null)
        "App built too early";
      release f "target"
    in
    let s = run ~during ~timeout:15. f refresh in
    expect_built_once f [ blocker; target; app ];
    expect (state f) "imported" (`List []);
    expect (import s target) "state" (str "cancelled"));

  test "cache_reuse_failure_trace_precedes_import_completion" (fun f ->
    let blocker, target, app = waiting f ~barrier:"target" "target" in
    set
      f
      "import"
      (`Assoc [ "behavior", str "fail"; "exit_barrier", str "import-exit" ]);
    let during () =
      ignore (wait_for_build f blocker);
      publish f [ out target ];
      wait_barrier f "import-exit-1";
      check (traces f "import_failed" <> []) "Missing fixture failure";
      check (reports f "cache-import-finished" = []) "Child has not yet exited";
      release f "blocker";
      ignore (wait_for_build f target);
      wait_event f "cache-import-finished" (fun e ->
        by_drv target e && status "cancelled" e);
      release f "target"
    in
    let s = run ~during ~timeout:15. f refresh in
    expect (state f) "import_attempts" (`Int 1);
    expect_built_once f [ blocker; target; app ];
    no_roots s;
    expect (one (imports s)) "state" (str "cancelled"));

  test "cache_reuse_cancels_unneeded_import_when_roots_finish" (fun f ->
    let blocker, target, app = waiting f "target" in
    set f "import" hangs;
    let s =
      follow f blocker (fun () ->
        publish f [ out target ];
        wait_import_start f target;
        (* Another local producer wins. No target build will start. *)
        make_local f [ out target ])
    in
    expect_built_once f [ blocker; app ];
    expect (state f) "imported" (`List []);
    expect (import s target) "state" (str "cancelled"));

  test
    "cache_reuse_cancels_queued_import_pruned_by_an_imported_ancestor"
    (fun f ->
       (* With --jobs 1 there are two request slots. Hold both. *)
       let blocker = root f "blocker" ~barrier:"blocker" in
       let second = root f "second-blocker" ~barrier:"blocker" in
       let dependency = node f "build-only-dependency" ~references:[] in
       let ancestor = node f "ancestor" ~deps:[ dependency ] ~references:[] in
       let app = root f "app" ~deps:[ ancestor ] in
       set f "import_by_path" (`Assoc [ out dependency, hangs ]);
       let long n = `Assoc [ "drvPath", str n.drv; "seconds", `Int 10000 ] in
       let args = history f (List.map long [ blocker; second ]) in
       let queued s = expect (job s "packages.app") "state" (str "queued") in
       let s =
         follow ~args f blocker (fun () ->
           queued (wait_for_build f second);
           publish f [ out dependency ];
           wait_import_start f dependency;
           publish f [ out ancestor ];
           ignore (wait_import f ancestor "imported");
           let held = wait_import f dependency "cancelled" in
           queued held;
           expect (activity held blocker) "state" (str "building");
           check
             (member dependency.drv (member "attempts" (state f)) = `Null)
             "Dependency built")
       in
       built (job s "packages.app");
       no_roots s;
       expect_built_once f [ blocker; second; app ];
       expect (state f) "imported" (strings [ out ancestor ]);
       expect (import s dependency) "state" (str "cancelled");
       expect (import s ancestor) "state" (str "imported");
       check
         (List.exists
            (fun e -> by_drv dependency e && status "cancelled" e)
            (reports f "cache-import-finished"))
         "Missing cancellation event");

  test
    "cache_reuse_preserves_submitted_dependency_import_after_ancestor_import"
    (fun f ->
       let gate = node f "gate" ~barrier:"gate" in
       let dependency =
         node f "build-only-dependency" ~deps:[ gate ] ~references:[]
       in
       let ancestor = node f "ancestor" ~deps:[ dependency ] ~references:[] in
       let app = root f "app" ~deps:[ ancestor ] in
       set
         f
         "import_by_path"
         (`Assoc
             [ out dependency, `Assoc [ "barrier", str "dependency-import" ] ]);
       let submitted s =
         expect (job s "packages.app") "state" (str "submitted")
       in
       let during () =
         ignore (wait_for_build f gate);
         publish f [ out dependency ];
         wait_barrier f "dependency-import";
         publish f [ out ancestor ];
         ignore (wait_import f ancestor "imported");
         (* Nix already started walking this dependency, so the import must
            survive even after the watcher has had time to catch up. *)
         wait_heartbeats f;
         let held = snapshot f in
         submitted held;
         expect (import held dependency) "state" (str "importing");
         release f "dependency-import";
         submitted (wait_import f dependency "imported");
         expect_built_once f [ gate ];
         release f "gate"
       in
       let s = run ~during ~timeout:15. f refresh in
       built (job s "packages.app");
       no_roots s;
       expect_built_once f [ gate; app ];
       equal_paths
         (values "imported" (state f))
         [ out ancestor; out dependency ];
       List.iter (fun e -> expect e "state" (str "imported")) (imports s);
       let finishes =
         List.filter (by_drv dependency) (reports f "cache-import-finished")
       in
       expect (one finishes) "state" (str "imported"));

  test "cache_reuse_bounds_concurrent_imports" (fun f ->
    let blocker = node f "blocker" ~barrier:"blocker" in
    let targets =
      List.init 3 (fun i -> node f (sprintf "target-%d" i) ~deps:[ blocker ])
    in
    ignore (root f "app" ~deps:targets);
    set f "import" (`Assoc [ "barrier", str "imports" ]);
    ignore
      (follow f blocker (fun () ->
         publish f (List.map out targets);
         wait f "two active imports" (fun () ->
           List.length (traces f "import_started") >= 2);
         wait_heartbeats f;
         expect (state f) "import_attempts" (`Int 2);
         release f "imports";
         ignore
           (observe_snapshot f (fun s ->
              count (status "imported") (imports s) = 3))));
    let update (active, peak) e =
      if kind "import_started" e
      then active + 1, max peak (active + 1)
      else if kind "import_finished" e
      then active - 1, peak
      else active, peak
    in
    check
      (List.fold_left update (0, 0) (trace f) = (0, 2))
      "Expected two concurrent workers");

  test
    "repeated_identical_cache_errors_share_one_warning_and_diagnostic"
    (fun f ->
       let blocker, target, app = waiting f "target" in
       let cause =
         "error: HTTP error 503 (Service Unavailable) querying " ^ remote
       in
       let paths = [ out target; out app ] in
       set
         f
         "path_info_error"
         (`Assoc
             [ "store", str remote
             ; "fresh_only", `Bool true
             ; "paths", strings paths
             ; "message", str cause
             ]);
       let s =
         follow f blocker (fun () ->
           wait f "three cache errors" (fun () ->
             List.length (traces f "path_info_failed") >= 3))
       in
       let warning = one (values "warnings" s) in
       includes warning cause;
       let file = one (cache_diagnostics f) in
       includes warning file;
       let details = Json.from_file (f.report / file) in
       equal_paths (values "paths" details) paths;
       check (has "diagnostics" cause details) "Missing cause";
       expect_built_once f [ blocker; target; app ])
