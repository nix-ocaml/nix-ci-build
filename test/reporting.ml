open Fixture

let no_retries = [ "--retries"; "0" ]
let log f entry = read (f.report / string "logPath" entry)

let unsupported_version f =
  ignore (root f "cached" ~cache:Cached);
  let reply =
    `Assoc
      [ "exit", `Int 1; "stderr", str "error: unrecognised flag '--version'" ]
  in
  set f "version_responses" (`Assoc [ "nix-eval-jobs", reply ])

let check_version f env expected =
  let s = run ~env f [ "--dry-run" ] in
  expect (member "context" s) "nixEvalJobsVersion" (str expected);
  excludes (summary f) "unrecognised flag";
  expect s "warnings" (`List [])

let failed_evaluation f =
  let s = run f ~expect_exit:`Failure [] in
  expect (one (list "jobs" s)) "attrs" (strings [ "packages.first" ]);
  check
    (list "errors" (member "evaluation" s) <> [])
    "Missing evaluation errors";
  check (Sys.file_exists f.summary) "Missing summary"

let tests test =
  test "report_log_filenames_are_safe_for_artifacts" (fun f ->
    let names =
      [ "cf50e29c358ece3a417cb47bf7d17b06b6219d65.patch?full_index=1"
      ; "cf50e29c358ece3a417cb47bf7d17b06b6219d65.patch~3Ffull_index=1"
      ; "source-" ^ String.make 100 '?'
      ; "plain-package"
      ]
    in
    let message i = sprintf "log-%d" i in
    let drvs =
      List.mapi
        (fun i name ->
           root
             f
             name
             ~attr:(sprintf "packages.item%d" i)
             ~extra:[ "log", strings [ message i ] ])
        names
    in
    let runtime = store_path "runtime?full_index=1" in
    set
      f
      "runtime_downloads"
      (`List [ `Assoc [ "path", str runtime; "seconds", `Int 0 ] ]);
    let s = run f copy_to in
    safe_logs f s;
    equal_paths
      (List.map (string "drvPath") (list "jobs" s))
      (List.map (fun n -> n.drv) drvs);
    equal_paths
      (List.map (string "path") (list "uploads" s))
      (List.map out drvs);
    let paths = List.map (fun n -> string "logPath" (activity s n)) drvs in
    distinct paths;
    List.iteri
      (fun i path -> includes (read (f.report / path)) (message i))
      paths;
    ignore (find "path" runtime (list "derivations" s)));

  test "failure_summary_references_artifact_safe_log" (fun f ->
    let patch =
      root f "source.patch?full_index=1" ~attr:"packages.patch" ~behavior:Fail
    in
    let s = run f ~expect_exit:`Failure no_retries in
    safe_logs f s;
    let failure = one (list "rootFailures" s) in
    expect failure "drvPath" (str patch.drv);
    includes (summary f) (string "logPath" failure);
    includes (log f failure) "fixture build output");

  test "native_tool_versions_take_precedence_over_package_metadata" (fun f ->
    ignore (root f "cached" ~cache:Cached);
    let env = [ version_env, "different-package-version" ] in
    let context = member "context" (run f ~env [ "--dry-run" ]) in
    expect context "nixVersion" (str "nix (Nix) 2.35.3");
    expect context "nixEvalJobsVersion" (str "nix-eval-jobs 2.35.0"));

  test "unsupported_version_flag_uses_explicit_package_metadata" (fun f ->
    unsupported_version f;
    let expected = "nix-eval-jobs 2.35.0-fixture (Nix package)" in
    check_version f [ version_env, "2.35.0-fixture" ] expected;
    includes (summary f) expected;
    no_commands f [ "path-info"; "derivation" ]);

  test
    "unsupported_version_flag_without_package_metadata_remains_unknown"
    (fun f ->
       unsupported_version f;
       List.iter
         (fun env -> check_version f env "unknown")
         [ []; [ version_env, "" ] ]);

  test "successful_build_only_outputs_are_uploaded_when_parent_fails" (fun f ->
    let compiler = node f "compiler" ~outputs:[ "out"; "dev" ] in
    let source = node f "source" ~deps:[ compiler ] in
    let app = root f "app" ~deps:[ source ] ~behavior:Fail in
    ignore (run f ~expect_exit:`Failure copy_to);
    let copied = values "copied" (state f) in
    List.iter
      (fun path -> check (List.mem path copied) ("Missing upload " ^ path))
      (out source :: outputs compiler);
    check
      (not (List.mem (out app) copied))
      "Attempted to upload unsuccessful build";
    let copies = commands f "copy" in
    check (copies <> []) "No copies started";
    List.iter
      (fun c ->
         List.iter
           (fun arg ->
              check
                (not
                   (String.contains arg '^' || Filename.check_suffix arg ".drv"))
                "Copy attempted to realize a derivation")
           (values "args" c))
      copies);

  test "upload_failure_warns_without_failing_successful_compilation" (fun f ->
    ignore (root f "app");
    set f "copy_failure" (`Bool true);
    let error = "cache upload fixture failure" in
    List.iter
      (fun env ->
         let s = run f ~env (copy_to @ no_retries) in
         expect s "status" (str "success");
         built (job s "packages.app");
         expect s "rootFailures" (`List []);
         let upload = one (list "uploads" s) in
         expect upload "state" (str "failed");
         includes (string "error" upload) error;
         includes (log f upload) error;
         check
           (List.exists (status "failed") (reports f "upload"))
           "Missing failed upload event";
         includes (summary f) "Build succeeded";
         includes (summary f) "Upload failures";
         let text = output f in
         includes text "1 cache sync failures";
         expect_line text "DONE " "";
         List.iter
           (fun prefix ->
              check
                (not (List.exists (String.starts_with ~prefix) (lines text)))
                ("Unexpected " ^ prefix))
           [ "FAIL "; "::error " ];
         if env = github_actions
         then expect_line text "::warning " error
         else expect_line text "WARN " "Cache sync failure")
      [ []; github_actions ]);

  test "upload_failure_does_not_hide_build_or_evaluation_failures" (fun f ->
    set f "copy_failure" (`Bool true);
    let app = root f "app" in
    let check_failure section =
      let s = run f ~expect_exit:`Failure (copy_to @ no_retries) in
      expect s "status" (str "failed");
      built (job s "packages.app");
      check
        (List.exists (status "failed") (list "uploads" s))
        "Missing upload failure";
      check (section s <> []) "Missing primary failure";
      includes (summary f) "Build failed"
    in
    let error =
      `Assoc
        [ "attr", str "packages.broken"
        ; "error", str "fixture evaluation error"
        ]
    in
    f.jobs <- error :: f.jobs;
    check_failure (fun s -> list "errors" (member "evaluation" s));
    f.jobs <- [];
    add_job f app;
    ignore (root f "broken" ~behavior:Fail);
    check_failure (list "rootFailures"));

  test "full_logs_survive_and_summary_stays_bounded" (fun f ->
    let line i = sprintf "build-line-%04d %s" i (String.make 150 'x') in
    ignore
      (root
         f
         "noisy"
         ~behavior:Fail
         ~extra:[ "log", strings (List.init 800 line) ]);
    ignore (run f ~expect_exit:`Failure no_retries);
    let logs = all_logs f in
    includes logs (line 0);
    includes logs (line 799);
    let text = summary f in
    check (String.length text < 1_000_000) "Oversized summary";
    excludes text (line 0);
    includes text "nix build");

  test "evaluation_process_error_preserves_partial_results" (fun f ->
    ignore (root f "first");
    set f "evaluation_exit" (`Int 1);
    set f "evaluation_stderr" (str "fixture evaluation exception");
    failed_evaluation f;
    includes (all_logs f) "fixture evaluation exception";
    check (events f <> []) "Empty event stream");

  test "decoded_evaluation_errors_are_visible_with_no_successful_jobs" (fun f ->
    let frame =
      "       ... while evaluating a package definition\n\
      \         at /nix/store/fixture-source/lib/attrsets.nix:1571:10:\n"
    in
    let cause = "error: attribute 'ocaml_pcre' missing" in
    let diagnostic =
      "error:\n"
      ^ String.concat "" (List.init 35 (fun _ -> frame))
      ^ cause
      ^ "\n       at /nix/store/fixture-source/ocaml/default.nix:2585:16:\n"
    in
    for i = 0 to 10 do
      let attr = sprintf "packages.failure-%02d" i in
      f.jobs <-
        `Assoc
          [ "attr", str attr
          ; "attrPath", strings (String.split_on_char '.' attr)
          ; "error", str diagnostic
          ; "fatal", `Bool false
          ]
        :: f.jobs
    done;
    let s =
      run f ~expect_exit:`Failure ~env:github_actions [ "--heartbeat"; "60" ]
    in
    expect s "jobs" (`List []);
    let evaluation = member "evaluation" s in
    expect evaluation "attrs" (`Int 11);
    check (List.length (list "errors" evaluation) = 11) "Lost evaluation errors";
    expect evaluation "complete" (`Bool true);
    let text = output f in
    includes text cause;
    includes (summary f) "error: attribute &#39;ocaml_pcre&#39; missing";
    includes text "11 evaluation errors";
    expect_line text "FAIL " "";
    expect_line text "::error " "ocaml_pcre";
    expect_line (String.lowercase_ascii text) "::group::" "evaluation";
    let lines = lines text in
    check
      (count (String.starts_with ~prefix:"::group::") lines
      = count (( = ) "::endgroup::") lines)
      "Unbalanced GitHub groups";
    no_commands f [ "build"; "copy" ]);

  test "malformed_evaluation_line_preserves_previous_jobs" (fun f ->
    ignore (root f "first");
    ignore (root f "second");
    set f "eval_invalid_after" (`Int 1);
    failed_evaluation f);

  test "output_option_takes_precedence_over_github_summary" (fun f ->
    ignore (root f "app");
    let inherited = f.dir / "github-step-summary.md" in
    write inherited "previous step\n";
    ignore (run f ~env:[ "GITHUB_STEP_SUMMARY", inherited ] []);
    check (read inherited = "previous step\n") "Overwrote previous step";
    includes (summary f) "app")
