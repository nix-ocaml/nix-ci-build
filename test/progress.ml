open Fixture

let submitted s =
  let job = job s "packages.app" in
  expect job "state" (str "submitted");
  check
    (number "buildSeconds" job = 0.)
    "Request time was charged as build time"

let tests test =
  test "live_progress_distinguishes_request_from_actual_build" (fun f ->
    let compiler =
      node f "compiler" ~barrier:"compiler" ~extra:[ "delay", `Float 0.6 ]
    in
    let app = root f "app" ~deps:[ compiler ] ~extra:[ "delay", `Float 0.02 ] in
    let during () =
      let s =
        observe_snapshot f (fun s ->
          List.exists
            (fun e ->
               by_drv compiler e
               && status "building" e
               && is "phase" "buildPhase" e)
            (list "derivations" s))
      in
      submitted s;
      check
        (not
           (List.exists
              (fun e -> by_drv app e && status "building" e)
              (list "derivations" s)))
        "App marked building while compiler was still running";
      release f "compiler"
    in
    let s = run ~during ~timeout:10. f [] in
    expect_line (output f) "BUILD " "compiler";
    includes (output f) "requests 1";
    let j = job s "packages.app" in
    let active = number "activeSeconds" j in
    check
      (active >= 0.6 && number "buildSeconds" j < active /. 2.)
      "App build duration included its dependency";
    let events = events f in
    let position kind node =
      index (fun e -> event kind e && by_drv node e) events
    in
    check
      (position "activity-stop" compiler < position "activity-start" app)
      "Root build started before dependency finished");

  test "short_build_prints_transitions_without_waiting_for_heartbeat" (fun f ->
    ignore (root f "short");
    ignore (run f ~timeout:10. [ "--heartbeat"; "60" ]);
    let lines = lines (output f) in
    let position prefix = index (line prefix "short") lines in
    check
      (position "REQUEST " < position "BUILD "
      && position "BUILD " < position "DONE ")
      "Incorrect transition order");

  test "verbose_preserves_detailed_lifecycle_events" (fun f ->
    let hit = root f "cached" ~cache:Cached in
    let dep = node f "downloaded" ~references:[] in
    let app = root f "app" ~deps:[ dep ] in
    f.cached <- [ out hit; out dep ];
    let s = run f ([ "--verbose"; "--heartbeat"; "60" ] @ copy_to) in
    let debug =
      List.filter_map
        (fun line ->
           if String.starts_with ~prefix:"DEBUG " line
           then
             Some
               (Json.from_string (String.sub line 6 (String.length line - 6)))
           else None)
        (lines (output f))
    in
    let emitted kind pred =
      check
        (List.exists (fun e -> event kind e && pred e) debug)
        ("Missing DEBUG " ^ kind)
    in
    emitted "job" (status "cached");
    emitted "activity-start" (status "downloading");
    emitted "activity-stop" (fun _ -> true);
    emitted "upload" (status "uploaded");
    cached (job s "packages.cached");
    built (job s "packages.app");
    expect_built_once f [ app ]);

  test
    "request_level_wait_is_reported_without_marking_package_building"
    (fun f ->
       let app = root f "app" in
       let reason = "waiting for a free build slot" in
       set
         f
         "request_wait"
         (`Assoc [ "reason", str reason; "barrier", str "request-wait" ]);
       let elapsed = ref 0. in
       let observed = ref `Null in
       let during () =
         let s = observe_snapshot f (fun s -> list "waits" s <> []) in
         let wait = one (list "waits" s) in
         observed := wait;
         expect wait "reason" (str reason);
         expect wait "drvs" (strings [ app.drv ]);
         elapsed := number "seconds" wait;
         check (!elapsed >= 0.) "Negative wait time";
         submitted s;
         check
           (not (List.exists (status "building") (list "derivations" s)))
           "Build active during wait";
         release f "request-wait"
       in
       let s = run ~during f [] in
       includes (output f) reason;
       expect s "waits" (`List []);
       built (job s "packages.app");
       let start = one (reports f "request-wait") in
       let stop = one (reports f "request-wait-ended") in
       expect stop "requestId" (member "requestId" start);
       expect start "id" (member "id" !observed);
       expect stop "id" (member "id" !observed);
       check (string "id" start <> "") "Missing wait identity";
       Interactive_reports.close
         (number "time" start)
         (number "startedAt" !observed);
       Interactive_reports.close
         (number "seconds" stop)
         (number "time" stop -. number "time" start);
       expect stop "drvs" (strings [ app.drv ]);
       check (number "seconds" stop >= !elapsed) "Wait time decreased");

  test
    "unknown_runtime_download_is_observed_validated_and_not_uploaded"
    (fun f ->
       let app = root f "app" in
       let path = store_path "unknown-runtime" in
       f.cached <- [ path ];
       let download =
         `Assoc
           [ "path", str path; "barrier", str "runtime"; "seconds", `Float 0.4 ]
       in
       set f "runtime_downloads" (`List [ download ]);
       let runtime s = find "path" path (list "derivations" s) in
       let during () =
         let s =
           observe_snapshot f (fun s ->
             List.exists
               (fun e -> is "path" path e && status "downloading" e)
               (list "derivations" s))
         in
         let d = runtime s in
         expect d "drvPath" `Null;
         expect d "kind" (str "download");
         expect d "neededBy" (strings [ "packages.app" ]);
         check
           (number "buildSeconds" d = 0.)
           "Runtime download counted as a build";
         release f "runtime"
       in
       let s = run ~during ~timeout:10. f copy_to in
       expect_line (output f) "FETCH " "unknown-runtime";
       let d = runtime s in
       cached d;
       expect d "outputPaths" (strings [ path ]);
       check (number "downloadSeconds" d >= 0.35) "Missing download time";
       expect (state f) "copied" (strings [ out app ]);
       check
         (List.exists
            (fun e -> member "store" e = `Null && has "paths" path e)
            (traces f "validity_query"))
         "Runtime output was not validated locally");

  test "download_activity_is_distinct_from_compilation" (fun f ->
    let compiler =
      node f "cached-compiler" ~extra:[ "download_delay", `Float 0.3 ]
    in
    let app = root f "app" ~deps:[ compiler ] in
    f.cached <- [ out compiler ];
    let s = run f copy_to in
    let start =
      one (List.filter (by_drv compiler) (reports f "activity-start"))
    in
    expect start "state" (str "downloading");
    expect_built_once f [ app ];
    expect_line (output f) "FETCH " "cached-compiler";
    cached (activity s compiler);
    expect (state f) "copied" (strings [ out app ]));

  test "completed_selected_output_download_is_not_reported_active" (fun f ->
    let dep = node f "split-library" ~outputs:[ "out"; "dev" ] ~references:[] in
    let app = root f "app" ~deps:[ dep ] ~barrier:"app" in
    f.cached <- outputs dep;
    let dev = List.assoc "dev" dep.outputs in
    let no_dev () =
      check (not (has "local" dev (state f))) "Fetched unselected dev output"
    in
    let during () =
      let held = wait_for_build f app in
      let downloaded = activity held dep in
      expect downloaded "state" (str "finished");
      expect downloaded "active" (`Int 0);
      expect downloaded "activeBuilds" (`Int 0);
      expect downloaded "activeDownloads" (`Int 0);
      check (has "local" (out dep) (state f)) "Missing selected output";
      no_dev ();
      let before = String.length (output f) in
      ignore
        (observe_snapshot f (fun s ->
           let a = activity s app in
           number "active" a > 0. && number "seconds" a >= 0.3));
      wait_heartbeats f;
      let text = output f in
      let progress = String.sub text before (String.length text - before) in
      includes progress "STATUS ";
      excludes progress "split-library";
      release f "app"
    in
    ignore (run ~during f [ "--cache-refresh"; "0" ]);
    expect_built_once f [ app ];
    no_dev ();
    expect (one (traces f "substituted")) "outputs" (strings [ out dep ]))
