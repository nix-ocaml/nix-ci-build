open Fixture

let plan = `Assoc [ "type", str "plan" ]
let queued path = `Assoc [ "type", str "upload-queued"; "path", str path ]

let finished path state =
  `Assoc [ "type", str "upload"; "path", str path; "state", str state ]

let report ?(tail = "") dir events =
  mkdir dir;
  let lines = List.map (fun e -> Json.to_string e ^ "\n") events in
  write (dir / "events.jsonl") (String.concat "" lines ^ tail)

let contents dir =
  if not (Sys.file_exists dir)
  then []
  else
    tree dir
    |> List.sort String.compare
    |> List.map (fun path ->
      path, if Sys.is_directory path then None else Some (read path))

let default_dir f = f.dir / "nix-ci-build-report"

(* Run against the existing store and report, without invoking the build
   harness's prepare step or passing its --flake and scheduling options. *)
let finish ?(default = false) ?(failure = false) f =
  let dir, args =
    if default
    then default_dir f, []
    else f.report, [ "--report-dir"; f.report ]
  in
  let before = contents dir in
  let command =
    Unix.realpath Sys.argv.(1) :: "finish-uploads" :: (args @ copy_to)
  in
  f.invocation <- f.invocation + 1;
  let status =
    with_child f (fun () ->
      Unix.chdir f.dir;
      exec_logged ~env:(fixture_env f []) ~log:(log_path f) command)
  in
  check (before = contents dir) "finish-uploads changed the original report";
  match status with
  | Unix.WEXITED 0 when not failure -> ()
  | WEXITED n when failure && n > 0 && n <> 127 -> ()
  | _ -> failwith "Unexpected finish-uploads exit"

let tests test =
  test
    "finish_uploads_copies_only_pending_local_outputs_from_last_plan"
    (fun f ->
       let old = store_path "old"
       and gone = store_path "collected" in
       let a = store_path "a"
       and b = store_path "b+dev_1.patch?x=1" in
       let done_ = store_path "uploaded"
       and failed = store_path "failed" in
       f.local <- [ old; a; b; done_; failed ];
       prepare f;
       report
         f.report
         ~tail:{|{"type":"upload","path":|}
         [ plan
         ; queued old
         ; queued a
         ; finished a "uploaded"
         ; plan
         ; queued a
         ; queued b
         ; queued a
         ; queued gone
         ; queued done_
         ; finished done_ "uploaded"
         ; queued failed
         ; finished failed "failed"
         ];
       finish f;
       let query = one (traces f "validity_query") in
       expect query "store" `Null;
       equal_paths (values "paths" query) [ a; b; gone ];
       let copy = one (commands f "copy") in
       check
         (has "args" "--stdin" copy
         && has "args" "--keep-going" copy
         && not (List.exists (fun path -> has "args" path copy) [ a; b ]))
         "Expected a single keep-going copy from stdin";
       let result = one (traces f "copy_finished") in
       expect result "destination" (str destination);
       equal_paths (values "paths" result) [ a; b ];
       check
         (List.length (traces f "command") = 2)
         "Unexpected build or evaluation");

  test "finish_uploads_rejects_non_output_paths_before_probing" (fun f ->
    let path = store_path "output" in
    let drv = store_path ~drv:true "package" in
    let invalid =
      [ "--all"
      ; "/tmp/output"
      ; "/nix/store/short-name"
      ; drv
      ; drv ^ "^*"
      ; path ^ "/child"
      ; path ^ ";echo"
      ; path ^ "\n" ^ store_path "injected"
      ]
    in
    prepare f;
    report f.report (plan :: List.map queued invalid);
    finish f;
    check (traces f "command" = []) "Invalid paths reached Nix");

  test "finish_uploads_is_a_noop_without_pending_paths" (fun f ->
    prepare f;
    finish f;
    report f.report [];
    finish f;
    let path = store_path "output" in
    report f.report [ plan; queued path; finished path "uploaded" ];
    finish f;
    check (traces f "command" = []) "Unexpected command for empty queue";
    report f.report [ plan; queued path ];
    finish f;
    ignore (one (traces f "validity_query"));
    no_commands f [ "copy" ]);

  test "finish_uploads_uses_the_default_report_directory" (fun f ->
    let path = store_path "output" in
    f.local <- [ path ];
    prepare f;
    report (default_dir f) [ plan; queued path ];
    finish ~default:true f;
    expect (state f) "copied" (strings [ path ]));

  test "finish_uploads_propagates_store_and_copy_errors" (fun f ->
    let path = store_path "output" in
    f.local <- [ path ];
    report f.report [ plan; queued path ];
    set
      f
      "validity_error"
      (`Assoc [ "store", `Null; "message", str "fixture store unavailable" ]);
    prepare f;
    finish ~failure:true f;
    includes (output f) "fixture store unavailable";
    ignore (one (traces f "validity_query"));
    no_commands f [ "copy" ];
    set f "validity_error" `Null;
    set f "copy_failure" (`Bool true);
    prepare f;
    finish ~failure:true f;
    includes (output f) "cache upload fixture failure";
    expect (one (traces f "copy_started")) "paths" (strings [ path ]);
    expect (state f) "copied" (`List []));

  test "finish_uploads_recovers_the_queue_after_sigint" (fun f ->
    ignore
      (Cancellation.blocked_uploads ~env:[] f (fun () -> signal f Sys.sigint));
    let paths = Cancellation.queued f in
    let before = List.length (traces f "command") in
    release f "uploads";
    finish f;
    equal_paths (values "copied" (state f)) paths;
    equal_paths (values "paths" (one (traces f "copy_finished"))) paths;
    check
      (List.length (traces f "command") = before + 2)
      "Unexpected work while resuming")
