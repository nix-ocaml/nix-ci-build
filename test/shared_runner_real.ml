open Test_support
open Shared_fixture

let scenario f =
  let _, manifest = prepare f (fixture ()) in
  let report = f.dir / "local-reports" in
  let run name =
    with_store ~worker:true f name (fun env ->
      ignore (command f.log env name (run_args f 2 report)));
    equal_paths (builds f) expected;
    List.iter
      (fun file ->
         check
           (Sys.file_exists (report / "aggregate" / file))
           ("Missing " ^ file))
      [ "index.html"; "aggregate.json" ]
  in
  run "cold";
  run "cached";
  let trace = events (report / "scheduler-events.jsonl") in
  let starts = List.filter (event "run_start") trace in
  check (List.length starts = 2) "Expected two runs";
  distinct (List.map (string "runId") starts);
  let groups = groups manifest
  and attempts = ref [] in
  List.iter
    (fun start ->
       let completed = ref [] in
       let run_events = List.filter (is "runId" (string "runId" start)) trace in
       List.iter
         (fun e ->
            match string "type" e with
            | "dispatched" ->
              let group = find "id" (string "groupId" e) groups in
              check
                (List.for_all
                   (fun id -> List.mem id !completed)
                   (values "needs" group))
                "Dispatched before prerequisites published";
              attempts := string "attemptId" e :: !attempts
            | "completed" ->
              expect e "status" (str "success");
              completed := string "groupId" e :: !completed
            | _ -> ())
         run_events;
       equal_paths !completed (ids groups);
       expect (last run_events) "type" (str "run_finish");
       expect (last run_events) "status" (str "success"))
    starts;
  distinct !attempts;
  check
    (List.length !attempts = 2 * List.length groups)
    "A worker attempt was missing";
  [ "builders", counts (builds f)
  ; "runs", `Int (List.length starts)
  ; "attempts", `Int (List.length !attempts)
  ; "provider", str "local"
  ]

let () = main scenario
