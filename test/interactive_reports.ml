open Fixture

let close actual expected =
  check (abs_float (actual -. expected) <= 0.1) "Inconsistent timeline duration"

let html f =
  let path = f.report / "report.html" in
  check
    (Sys.file_exists path && String.length (read path) > 0)
    "Missing HTML report"

let tests test =
  test "parallel_output_downloads_have_independent_timeline_intervals" (fun f ->
    let dependency =
      node
        f
        "shared-download"
        ~outputs:[ "out"; "dev" ]
        ~references:[]
        ~extra:[ "download_barrier", str "downloads" ]
    in
    let first = root f "first" ~deps:[ dependency ] in
    let second = node f "second" in
    let inputs = `Assoc [ dependency.drv, strings [ "dev" ] ] in
    let second = { second with inputs } in
    f.derivations <-
      List.map
        (fun (drv, value) ->
           ( drv
           , if drv = second.drv
             then replace value "inputDrvs" inputs
             else value ))
        f.derivations;
    add_job f second;
    f.cached <- outputs dependency;
    let during () =
      wait f "two independent downloads" (fun () ->
        List.length
          (List.filter (by_drv dependency) (reports f "activity-start"))
        = 2);
      let downloads =
        List.filter (by_drv dependency) (reports f "activity-start")
      in
      equal_paths (List.map (string "path") downloads) (outputs dependency);
      List.iter (fun e -> expect e "activityKind" (str "download")) downloads;
      distinct (List.map (string "activityId") downloads);
      distinct (List.map (string "requestId") downloads);
      check
        (not (List.exists (by_drv dependency) (reports f "activity-stop")))
        "Download completed before release";
      release f "downloads"
    in
    let s =
      run ~during f ([ "--jobs"; "2"; "--cache-refresh"; "0" ] @ copy_to)
    in
    let starts = reports f "activity-start"
    and stops = reports f "activity-stop" in
    check (List.length starts = 4) "Unexpected activity count";
    equal_paths
      (List.map (string "activityId") starts)
      (List.map (string "activityId") stops);
    List.iter
      (fun start ->
         let stop = find "activityId" (string "activityId" start) stops in
         List.iter
           (fun key -> expect stop key (member key start))
           [ "drvPath"; "path"; "requestId"; "attempt"; "activityKind" ];
         expect start "attempt" (`Int 0);
         check
           (number "time" start <= number "time" stop)
           "Activity ended before starting";
         close
           (number "activitySeconds" stop)
           (number "time" stop -. number "time" start))
      starts;
    let phases = reports f "phase" in
    equal_paths
      (List.sort_uniq String.compare (List.map (string "drvPath") phases))
      [ first.drv; second.drv ];
    List.iter
      (fun phase ->
         let id = string "activityId" phase in
         let start = find "activityId" id starts
         and stop = find "activityId" id stops in
         expect phase "activityKind" (str "build");
         List.iter
           (fun key -> expect phase key (member key start))
           [ "requestId"; "attempt" ];
         check
           (number "time" start <= number "time" phase
           && number "time" phase <= number "time" stop)
           "Phase outside activity interval")
      phases;
    List.iter
      (fun stage ->
         let events = List.filter (is "stage" stage) (reports f "stage") in
         check
           (List.map (string "state") events = [ "started"; "finished" ])
           "Missing stage interval";
         let start = List.hd events
         and stop = List.hd (List.tl events) in
         check
           (number "time" start <= number "time" stop)
           "Stage ended before starting";
         List.iter
           (fun activity ->
              check
                (number "time" stop <= number "time" activity)
                "Activity preceded planning")
           starts)
      [ "evaluation"; "planning" ];
    expect_built_once f [ first; second ];
    let uploads = list "uploads" s in
    check (List.length uploads = 2) "Unexpected upload count";
    List.iter
      (fun upload ->
         expect upload "state" (str "uploaded");
         check
           (number "queuedAt" upload <= number "startedAt" upload
           && number "startedAt" upload <= number "finishedAt" upload
           && number "finishedAt" upload
              <= number "finishedAt" (member "context" s))
           "Invalid upload interval";
         close
           (number "seconds" upload)
           (number "finishedAt" upload -. number "startedAt" upload);
         let start =
           one
             (List.filter
                (is "path" (string "path" upload))
                (reports f "upload-start"))
         in
         close (number "time" start) (number "startedAt" upload))
      uploads;
    html f);

  test "saved_report_renders_without_a_flake_or_nix_commands" (fun f ->
    ignore (root f "cached" ~cache:Cached);
    ignore (run f [ "--dry-run" ]);
    html f;
    Sys.remove (f.report / "report.html");
    let snapshot = read (f.report / "results.json")
    and events = read (events_path f)
    and commands = trace f in
    let code =
      with_child f ~timeout:10. (fun () ->
        exec_logged
          ~env:(fixture_env f [])
          ~log:(f.dir / "render-report.log")
          [ Sys.argv.(1); "--render-report"; f.report ])
    in
    check (code = Unix.WEXITED 0) "Saved report rendering failed";
    html f;
    check
      (read (f.report / "results.json") = snapshot)
      "Renderer changed snapshot";
    check (read (events_path f) = events) "Renderer changed event stream";
    check (trace f = commands) "Renderer invoked Nix")
