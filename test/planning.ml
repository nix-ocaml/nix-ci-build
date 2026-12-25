open Fixture

let dry_run f = run f [ "--dry-run" ]
let plan = member "plan"
let graph f = one (traces f "derivation_query")
let split = [ "out"; "dev" ]
let paths entries = List.concat_map (values "paths") entries

let local_probes f =
  List.filter (fun e -> member "store" e = `Null) (traces f "validity_query")

let fallback f = List.filter (is "store" remote) (traces f "validity_query")
let warnings s = String.concat "\n" (values "warnings" s)

let evaluation_complete s =
  expect (member "evaluation" s) "complete" (`Bool true)

let builds s nodes =
  equal_paths
    (List.map (string "drvPath") (list "builds" (plan s)))
    (List.map (fun n -> n.drv) nodes)

let no_work s =
  List.iter
    (fun field -> expect (plan s) field (`List []))
    [ "builds"; "downloads"; "unknown" ]

let bounded_queries queries =
  check
    (queries <> [] && List.length queries <= 2)
    "Expected one or two batched queries"

let check_remote_probe command =
  let rec check_args seen_store = function
    | "--store" :: store :: rest ->
      check (store = remote) "Unexpected cache";
      check_args true rest
    | "--option" :: "substituters" :: "" :: _ ->
      failwith "Substituters disabled"
    | _ :: rest -> check_args seen_store rest
    | [] -> check seen_store "Unexpected local installable resolution"
  in
  check_args false (values "rawArgs" command)

let sizes nar download = [ "narSize", `Int nar; "downloadSize", `Int download ]

let mixed_roots f =
  let unused = node f "unused-compiler" ~behavior:Fail in
  let unused_runtime = node f "unused-runtime" ~references:[] in
  let skipped =
    root
      f
      "skipped"
      ~deps:[ unused ]
      ~references:[ out unused_runtime ]
      ~cache:Cached
  in
  let build_tool = node f "compiler-build-tool" ~behavior:Fail in
  let leaf = node f "runtime-leaf" ~references:[] ~extra:(sizes 400 200) in
  let runtime =
    node f "runtime" ~references:[ out leaf ] ~extra:(sizes 1000 500)
  in
  let compiler =
    root
      f
      "compiler"
      ~deps:[ build_tool ]
      ~references:[ out runtime ]
      ~outputs:split
      ~extra:(sizes 4000 2000)
      ~cache:Cached
  in
  let local = node f "local-input" ~references:[] in
  let app = root f "app" ~deps:[ compiler; local ] in
  f.local <- [ out local ];
  f.cached <-
    List.concat_map outputs [ skipped; unused_runtime; compiler; runtime; leaf ];
  let s = dry_run f in
  cached (job s "packages.skipped");
  cached (job s "packages.compiler");
  not_cached (job s "packages.app");
  let graph = graph f in
  expect graph "roots" (strings [ app.drv ]);
  equal_paths
    (values "returned" graph)
    [ app.drv; compiler.drv; local.drv; build_tool.drv ];
  builds s [ app ];
  let downloads = list "downloads" (plan s) in
  equal_paths
    (List.map (string "path") downloads)
    (List.map out [ compiler; runtime; leaf ]);
  let download n = find "path" (out n) downloads in
  expect (download compiler) "downloadSize" (`Int 2000);
  expect (download runtime) "narSize" (`Int 1000);
  expect (download leaf) "downloadSize" (`Int 200);
  check
    (has "localOutputs" (out local) (plan s))
    "Local input missing from plan";
  expect (plan s) "unknown" (`List []);
  let queried = paths (traces f "path_info" @ traces f "validity_query") in
  List.iter
    (fun n -> check (not (List.mem (out n) queried)) "Probed an unused output")
    [ skipped; unused_runtime ];
  let local_commands =
    traces f "command"
    |> List.filter (fun c ->
      is "tool" "nix-store" c && has "args" "--check-validity" c)
  in
  check (local_commands <> []) "Missing direct local validity checks";
  List.iter
    (fun c ->
       check
         (not (has "args" "--store" c))
         "Local probes must use the default store";
       List.iter
         (fun arg -> check (has "args" arg c) arg)
         [ "--print-invalid"; "--stdin" ])
    local_commands;
  let remote_commands = commands f "path-info" in
  check (remote_commands <> []) "Missing remote probes";
  List.iter check_remote_probe remote_commands;
  no_commands f [ "build"; "copy" ]

let missing_output mode f =
  set f "path_info_missing_output" (str mode);
  let entries =
    List.init 48 (fun i ->
      let n = root f (sprintf "probe-%03d" i) in
      if i mod 3 = 0
      then f.local <- out n :: f.local
      else if i mod 3 = 1
      then f.cached <- out n :: f.cached;
      n)
  in
  let available, missing =
    List.partition (fun n -> List.mem (out n) (f.cached @ f.local)) entries
  in
  let s = run f [ "--dry-run"; "--heartbeat"; "60" ] in
  List.iter (fun n -> cached (job s ("packages." ^ n.name))) available;
  builds s missing;
  expect s "warnings" (`List []);
  excludes (output f) "don't know how to build";
  excludes (summary f) "is not valid";
  bounded_queries (local_probes f);
  ignore (one (fallback f));
  let probes = traces f "path_info" in
  check
    (List.length probes <= 2 && List.for_all (is "store" remote) probes)
    "Unexpected number or source of path-info queries";
  equal_paths (values "roots" (graph f)) (List.map (fun n -> n.drv) missing);
  no_commands f [ "build"; "copy" ]

let diagnostics f s =
  let files = cache_diagnostics f in
  check
    (List.exists (contains (warnings s)) files)
    "Warning omitted diagnostic log";
  List.map (fun file -> Json.from_file (f.report / file)) files

let partial_hits f =
  let hit = root f "cached" in
  let missing = root f "missing" in
  f.cached <- [ out hit ];
  hit, missing

let tests test =
  test "dry_run_drains_more_than_128_evaluated_roots" (fun f ->
    for i = 0 to 159 do
      ignore (root f (sprintf "package-%03d" i))
    done;
    let s = dry_run f in
    check (List.length (list "jobs" s) = 160) "Lost evaluated roots";
    evaluation_complete s;
    no_commands f [ "build"; "copy" ];
    includes (summary f) "160";
    check (Sys.file_exists (f.report / "plan.json")) "Missing plan");

  test "aliases_are_preserved_but_derivation_is_built_once" (fun f ->
    let n = root f "aliased" ~attr:"packages.first" in
    add_job f n ~attr:"legacyPackages.second";
    let j = one (list "jobs" (run f [])) in
    equal_paths (values "attrs" j) [ "packages.first"; "legacyPackages.second" ];
    expect_built_once f [ n ];
    built j);

  test "local_and_remote_hits_are_not_rebuilt" (fun f ->
    let local = root f "local" ~cache:Local in
    let hit = root f "cached" ~cache:Cached in
    let fresh = root f "fresh" in
    f.local <- [ out local ];
    f.cached <- [ out hit ];
    let s = run f [] in
    cached (job s "packages.local");
    cached (job s "packages.cached");
    built (job s "packages.fresh");
    expect_built_once f [ fresh ]);

  test "large_cached_set_skips_graph_and_store_queries" (fun f ->
    let build = ref (node f "unused-build-leaf" ~behavior:Fail) in
    let runtime = ref (node f "unused-runtime-leaf" ~references:[]) in
    for i = 0 to 23 do
      build := node f (sprintf "unused-build-%02d" i) ~deps:[ !build ];
      runtime :=
        node f (sprintf "unused-runtime-%02d" i) ~references:[ out !runtime ]
    done;
    for i = 0 to 999 do
      let n =
        root
          f
          (sprintf "cached-%04d" i)
          ~deps:[ !build ]
          ~outputs:(if i mod 3 = 0 then split else [ "out" ])
          ~references:[ out !runtime ]
          ~cache:Cached
      in
      f.cached <- outputs n @ f.cached
    done;
    let s =
      run f (copy_to @ [ "--cache-refresh"; "0.05"; "--heartbeat"; "60" ])
    in
    check (List.length (list "jobs" s) = 1000) "Missing cached jobs";
    check
      (List.length (lines (String.trim (output f))) < 30)
      "Excessive CLI output";
    includes (output f) "1000";
    check
      (count (status "cached") (reports f "job") = 1000)
      "Cached job events missing";
    evaluation_complete s;
    List.iter cached (list "jobs" s);
    check (List.length (list "roots" (plan s)) = 1000) "Missing plan roots";
    no_work s;
    no_commands f [ "derivation"; "path-info"; "build"; "copy" ];
    check (traces f "validity_query" = []) "Unexpected validity probes";
    expect_built_once f [];
    expect s "uploads" (`List []);
    no_reuse f s);

  test
    "stale_negative_cache_status_is_rechecked_in_batches_before_graph"
    (fun f ->
       let compiler = node f "unused-compiler" ~behavior:Fail in
       for i = 0 to 159 do
         let n =
           root
             f
             (sprintf "now-cached-%03d" i)
             ~deps:[ compiler ]
             ~outputs:(if i mod 7 = 0 then split else [ "out" ])
         in
         if i mod 4 = 0
         then f.local <- outputs n @ f.local
         else f.cached <- outputs n @ f.cached
       done;
       let s = dry_run f in
       List.iter cached (list "jobs" s);
       no_work s;
       let local = local_probes f in
       let remote_checks =
         List.filter (is "store" remote) (traces f "path_info")
       in
       bounded_queries local;
       bounded_queries remote_checks;
       equal_paths (paths local) (f.local @ f.cached);
       equal_paths (paths remote_checks) f.cached;
       no_commands f [ "derivation"; "build"; "copy" ]);

  test
    "mixed_cached_roots_only_plan_required_dependencies_and_runtime_closure"
    mixed_roots;

  let incomplete ~unknown f =
    let deps, cache, missing =
      if unknown
      then [], Cached, [ "dev" ]
      else [ node f "compiler" ], Not_built, []
    in
    let app = root f "app" ~deps ~outputs:split ~cache ~unknown:missing in
    f.cached <- [ out app ];
    let s = dry_run f in
    builds s (app :: deps);
    not_cached (job s "packages.app");
    check (commands f "derivation" <> []) "Expected a graph query"
  in
  test
    "partial_multioutput_cache_hit_still_requires_build"
    (incomplete ~unknown:false);
  test
    "cached_hint_with_unknown_output_path_does_not_skip_work"
    (incomplete ~unknown:true);

  test
    "local_cached_root_outputs_are_uploaded_without_expanding_graph"
    (fun f ->
       let unused = node f "unused-compiler" ~behavior:Fail in
       let local =
         root f "local" ~deps:[ unused ] ~outputs:split ~cache:Local
       in
       let hit = root f "remote" ~deps:[ unused ] ~cache:Cached in
       f.local <- outputs local;
       f.cached <- [ out hit ];
       let s = run f copy_to in
       List.iter cached (list "jobs" s);
       equal_paths (values "copied" (state f)) f.local;
       let uploads = list "uploads" s in
       check
         (List.length uploads = 2 && List.for_all (status "uploaded") uploads)
         "Expected two local uploads";
       no_commands f [ "derivation"; "build" ];
       expect_built_once f [];
       no_work s);

  test "plan_separates_downloads_from_builds" (fun f ->
    let download = node f "downloaded-compiler" ~extra:(sizes 4096 2048) in
    let local = node f "local-dependency" in
    let app = root f "app" ~deps:[ download; local ] in
    f.cached <- [ out download ];
    f.local <- [ out local ];
    let s = dry_run f in
    builds s [ app ];
    ignore (find "path" (out download) (list "downloads" (plan s)));
    check (has "localOutputs" (out local) (plan s)) "Missing local output";
    no_commands f [ "build" ]);

  test "cache_error_keeps_partial_hits_and_reports_warning" (fun f ->
    let hit, missing = partial_hits f in
    let noise =
      List.init 70 (fun i ->
        "  " ^ store_path (sprintf "unrelated-planner-path-%03d" i))
    in
    let cause =
      "error: HTTP error 503 (Service Unavailable) querying " ^ remote
    in
    let message =
      cause
      ^ "\n\
         these 70 paths will be fetched (100 MiB download, 200 MiB unpacked):\n"
      ^ String.concat "\n" noise
    in
    set
      f
      "path_info_error"
      (`Assoc [ "store", str remote; "message", str message ]);
    let s = dry_run f in
    cached (job s "packages.cached");
    builds s [ missing ];
    let warning = warnings s in
    includes warning cause;
    check (String.length warning < 1024) "Cache warning too long";
    List.iter
      (fun text ->
         includes text "HTTP error 503";
         includes text remote;
         excludes text "unrelated-planner-path")
      [ warning; output f; summary f ];
    let detail = List.find (has "diagnostics" cause) (diagnostics f s) in
    check (has "command" "path-info" detail) "Missing path-info command";
    check (has "paths" (out hit) detail) "Missing cache hit";
    (* The diagnosis must still work when the cause rolled out of the tail. *)
    excludes (String.concat "\n" (values "stderrTail" detail)) cause);

  test
    "missing_cache_paths_without_json_preserve_all_available_hits"
    (missing_output "none");
  test
    "partial_cache_json_preserves_initial_and_omitted_hits"
    (missing_output "partial");

  test "malformed_cache_json_is_an_actionable_warning" (fun f ->
    let app = root f "app" in
    set f "path_info_malformed_json" (`Bool true);
    let s = dry_run f in
    builds s [ app ];
    includes (String.lowercase_ascii (warnings s)) "json";
    includes (warnings s) remote;
    includes (String.lowercase_ascii (output f)) "json";
    check (fallback f = []) "Malformed JSON triggered fallback";
    let detail = List.hd (diagnostics f s) in
    check
      (String.trim (string "stdout" detail) = "{\"unfinished\":")
      "Malformed output lost";
    check (has "command" "path-info" detail) "Missing path-info command";
    expect detail "paths" (strings [ out app ]));

  test "failed_fallback_validity_does_not_invent_cache_hits" (fun f ->
    let hit, missing = partial_hits f in
    set f "path_info_missing_output" (str "none");
    let cause = "error: TLS certificate verification failed for " ^ remote in
    set
      f
      "validity_error"
      (`Assoc [ "store", str remote; "exit", `Int 7; "message", str cause ]);
    let s = dry_run f in
    builds s [ hit; missing ];
    List.iter not_cached (list "jobs" s);
    includes (warnings s) cause;
    ignore (one (fallback f));
    ignore (one (commands f "path-info"));
    let failed =
      List.find (has "command" "--check-validity") (diagnostics f s)
    in
    expect failed "status" (str "exit 7");
    expect failed "stdout" (str "");
    equal_paths (values "paths" failed) [ out hit; out missing ]);

  test "abnormal_metadata_exit_is_not_suppressed_by_normal_misses" (fun f ->
    let _, missing = partial_hits f in
    (* Only the ordinary miss diagnostic accompanies the unexpected exit. *)
    set
      f
      "path_info_error"
      (`Assoc [ "store", str remote; "exit", `Int 7; "message", str "" ]);
    let s = dry_run f in
    cached (job s "packages.cached");
    builds s [ missing ];
    includes (warnings s) "exit 7";
    includes (warnings s) remote;
    check (fallback f = []) "Unexpected fallback";
    check
      (List.exists
         (fun d -> is "status" "exit 7" d && has "command" "path-info" d)
         (diagnostics f s))
      "Missing exit 7 diagnostic");

  test "graph_json_larger_than_16_mib_is_not_truncated" (fun f ->
    let padding = String.make ((16 * 1024 * 1024) + 1024) 'x' in
    let large =
      root f "large" ~extra:[ "env", `Assoc [ "fixturePadding", str padding ] ]
    in
    let s = dry_run f in
    builds s [ large ];
    evaluation_complete s);

  test "explain_shows_transitive_path_without_building" (fun f ->
    let llvm = node f "llvm" in
    let rust = node f "rust" ~deps:[ llvm ] in
    let git = node f "git" ~deps:[ rust ] in
    ignore (root f "piaf" ~deps:[ git ]);
    ignore (run f [ "--explain"; "packages.piaf" ]);
    no_commands f [ "build"; "copy" ];
    List.iter (includes (output f)) [ "packages.piaf"; "git"; "rust"; "llvm" ]);

  test "compare_reports_new_dependency_work" (fun f ->
    ignore (root f "app");
    ignore (dry_run f);
    let previous = f.dir / "previous-plan.json" in
    write previous (read (f.report / "plan.json"));
    let compiler = node f "new-compiler" in
    f.jobs <- [];
    ignore (root f "app-v2" ~attr:"packages.app" ~deps:[ compiler ]);
    let s = run f [ "--dry-run"; "--compare"; previous ] in
    includes (Json.to_string (member "planDiff" s)) "new-compiler";
    includes (summary f) "new-compiler")
