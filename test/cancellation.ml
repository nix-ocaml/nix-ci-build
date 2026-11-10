open Fixture

let queued f = List.map (string "path") (reports f "upload-queued")
let started f = List.length (traces f "copy_started")

let start_drain f =
  signal f Sys.sigint;
  wait_event f "upload-drain" (fun _ -> true)

let blocked_uploads ?(env = github_actions) ?(timeout = 4.) f body =
  let outputs = [ "out"; "dev"; "doc"; "static" ] in
  ignore (root f ~outputs "app");
  set f "copy_barrier" (str "uploads");
  let during () =
    (* Copies can start before all four outputs are admitted. *)
    wait f "two active copies" (fun () -> started f = 2);
    wait f "four admitted outputs" (fun () ->
      List.length (queued f) = List.length outputs);
    body ()
  in
  run ~expect_exit:`Cancelled ~timeout ~env ~during f copy_to

let tests test =
  test "sigint_keeps_cancelled_results_and_existing_logs" (fun f ->
    let message = "started slow fixture" in
    let slow =
      root f "slow" ~barrier:"build" ~extra:[ "log", strings [ message ] ]
    in
    let during () =
      wait_trace f "build_started" (is "drv" slow.drv);
      wait f "build log" (fun () -> contains (all_logs f) message);
      signal f Sys.sigint
    in
    let s = run ~expect_exit:`Cancelled ~timeout:10. ~during f [] in
    let check_cancelled entry =
      expect entry "state" (str "cancelled");
      check (member "finishedAt" entry <> `Null) "Missing finish time"
    in
    List.iter check_cancelled (list "jobs" s);
    let derivations = list "derivations" s in
    check (derivations <> []) "Cancelled activities missing";
    List.iter
      (fun entry ->
         check_cancelled entry;
         let elapsed = number "finishedAt" entry -. number "startedAt" entry in
         check
           (abs_float (number "seconds" entry -. elapsed) <= 0.1)
           "Inconsistent elapsed time")
      derivations;
    includes (all_logs f) message;
    Interactive_reports.html f;
    check (Sys.file_exists f.summary) "Missing cancellation summary");

  test "actions_sigint_stops_builds_and_finishes_queued_uploads" (fun f ->
    let slow = root f "slow" ~barrier:"build" in
    let s =
      blocked_uploads f ~timeout:10. (fun () ->
        wait_trace f "build_started" (is "drv" slow.drv);
        start_drain f;
        release f "uploads")
    in
    expect (job s "packages.slow") "state" (str "cancelled");
    built (job s "packages.app");
    List.iter (fun u -> expect u "state" (str "uploaded")) (list "uploads" s);
    equal_paths (values "copied" (state f)) (queued f);
    check (started f = 4) "Expected all four uploads to start");

  test "actions_sigint_limits_time_for_stalled_uploads" (fun f ->
    let s = blocked_uploads f ~timeout:10. (fun () -> signal f Sys.sigint) in
    List.iter (fun u -> expect u "state" (str "cancelled")) (list "uploads" s);
    check (reports f "upload-drain" <> []) "Upload drain never started";
    check (reports f "upload" = []) "Unexpected completed upload");

  test "actions_sigterm_interrupts_upload_drain" (fun f ->
    ignore
      (blocked_uploads f (fun () ->
         start_drain f;
         signal f Sys.sigterm)));

  test "second_sigint_stops_a_full_upload_queue" (fun f ->
    (* Two active copies and 64 queued. The next output blocks admission. *)
    let outputs = "out" :: List.init 67 (sprintf "extra%d") in
    ignore (root f "app" ~outputs);
    set f "copy_barrier" (str "uploads");
    let during () =
      wait f "full upload queue" (fun () ->
        count (has "args" "--add-root") (traces f "command") >= 67
        && started f = 2);
      start_drain f;
      signal f Sys.sigint
    in
    let s =
      run
        ~expect_exit:`Cancelled
        ~env:github_actions
        ~timeout:4.
        ~during
        f
        copy_to
    in
    let paths = queued f in
    distinct paths;
    check (List.length paths = 66) "Incorrect admission count";
    equal_paths (List.map (string "path") (list "uploads" s)) paths;
    check (started f = 2) "More copies started during cancellation";
    check (reports f "upload" = []) "Unexpected completed upload");

  test "local_sigint_cancels_uploads_immediately" (fun f ->
    ignore (blocked_uploads ~env:[] f (fun () -> signal f Sys.sigint));
    check (reports f "upload-drain" = []) "Unexpected upload drain");

  test "sigterm_preserves_built_packages_and_cancels_upload_queue" (fun f ->
    let s = blocked_uploads f (fun () -> signal f Sys.sigterm) in
    built (job s "packages.app");
    let uploads = list "uploads" s in
    check (List.length uploads = 4) "Lost admitted uploads";
    List.iter (fun u -> expect u "state" (str "cancelled")) uploads;
    let started = ref [] in
    List.iter
      (fun u ->
         check
           (number "queuedAt" u <= number "finishedAt" u
           && number "finishedAt" u <= number "finishedAt" (member "context" s)
           )
           "Invalid cancelled upload interval";
         if member "startedAt" u = `Null
         then check (number "seconds" u = 0.) "Queued upload has elapsed time"
         else (
           started := string "path" u :: !started;
           check
             (number "queuedAt" u <= number "startedAt" u
             && number "startedAt" u <= number "finishedAt" u)
             "Invalid started upload interval";
           Interactive_reports.close
             (number "seconds" u)
             (number "finishedAt" u -. number "startedAt" u)))
      uploads;
    check
      (!started <> [] && List.length !started < 4)
      "Expected both started and queued uploads";
    equal_paths (List.map (string "path") (reports f "upload-start")) !started;
    Interactive_reports.html f;
    check (Sys.file_exists f.summary) "Missing cancellation summary")
