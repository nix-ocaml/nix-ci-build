open Test_support
open Shared_fixture

type snapshot =
  { pid : int
  ; parent : int
  ; state : string
  ; identity : string
  }

(* Include the start time and command so cleanup cannot signal a reused PID. *)
let snapshot pid =
  let args =
    [| "ps"
     ; "-ww"
     ; "-o"
     ; "pid=,ppid=,stat=,lstart=,command="
     ; "-p"
     ; string_of_int pid
    |]
  in
  let ic = Unix.open_process_args_in "ps" args in
  let text =
    Fun.protect
      ~finally:(fun () -> ignore (Unix.close_process_in ic))
      (fun () -> In_channel.input_all ic |> String.trim)
  in
  match Str.bounded_split (Str.regexp "[ \t]+") text 4 with
  | [ _; parent; state; identity ] ->
    Some { pid; parent = int_of_string parent; state; identity }
  | _ -> None

let live prev =
  match snapshot prev.pid with
  | Some s ->
    s.identity = prev.identity && not (String.starts_with ~prefix:"Z" s.state)
  | None -> false

let snapshots items =
  `List
    (List.map
       (fun s ->
          `Assoc
            [ "pid", `Int s.pid
            ; "parent", `Int s.parent
            ; "state", str s.state
            ; "identity", str s.identity
            ])
       items)

let check_trace report =
  let scheduler = events (report / "scheduler-events.jsonl") in
  let cancelled trace terminal =
    expect (last trace) "type" (str terminal);
    expect (last trace) "status" (str "cancelled")
  in
  cancelled scheduler "run_finish";
  let attempt = find "type" "dispatched" scheduler in
  let worker =
    report
    / "runs"
    / string "runId" attempt
    / string "groupId" attempt
    / string "attemptId" attempt
  in
  expect (read_json (worker / "execution.json")) "status" (str "cancelled");
  let trace = events (worker / "execution-events.jsonl") in
  cancelled trace "attempt_finish";
  check
    (not
       (List.exists
          (fun e ->
             event "phase_finish" e
             && is "phase" "publish" e
             && is "status" "success" e)
          trace))
    "Cancelled worker published success"

let cancel ?wrapper ?child f name checkpoint =
  let report = f.dir / "reports" / name in
  let tracked = ref []
  and interrupted = ref 0. in
  let track pid =
    match snapshot pid with
    | Some s ->
      tracked := s :: !tracked;
      s
    | None -> fail "PID %d disappeared before cancellation" pid
  in
  let during (process : process) =
    let pid_file timeout file =
      wait_for ~timeout process file (fun () ->
        Sys.file_exists file && String.trim (read file) <> "");
      int_of_string (String.trim (read file))
    in
    let rec ancestors pid =
      check
        (pid > 1 && pid <> Unix.getpid ())
        "Active command must descend from our local executor";
      let s = track pid in
      if pid <> process.pid then ancestors s.parent
    in
    ancestors (pid_file 30. checkpoint);
    check
      (List.exists (fun s -> contains s.identity "--execute-plan") !tracked)
      "Worker PID was not captured";
    Option.iter (fun path -> ignore (track (pid_file 5. path))) child;
    interrupted := now ();
    Unix.kill process.pid Sys.sigterm
  in
  let cleanup () =
    List.iter
      (fun s ->
         if live s
         then
           try Unix.kill s.pid Sys.sigkill with
           | Unix.Unix_error (ESRCH, _, _) -> ())
      !tracked
  in
  Fun.protect ~finally:cleanup (fun () ->
    with_store ~worker:true ?wrapper f name (fun env ->
      let _, record =
        command
          ~during
          ~timeout:15.
          ~allow_failure:true
          f.log
          env
          name
          (run_args f 1 report)
      in
      List.iter
        (fun stream ->
           write
             (report / ("runner." ^ stream))
             (read (f.log.logs / string stream record)))
        [ "stdout"; "stderr" ];
      expect record "exitCode" (`Int 130);
      let deadline = now () +. 3. in
      while now () < deadline && List.exists live !tracked do
        Unix.sleepf 0.05
      done;
      let survivors = List.filter live !tracked in
      write_json
        (report / "cancellation-processes.json")
        (`Assoc
            [ "seconds", `Float (now () -. !interrupted)
            ; "tracked", snapshots !tracked
            ; "survivors", snapshots survivors
            ]);
      if survivors <> []
      then
        fail
          "%s left active children: %s"
          name
          (Json.to_string (snapshots survivors));
      check_trace report;
      List.length !tracked))

let scenario f =
  let builder = f.dir / "builder.pid"
  and sleeper = f.dir / "sleep.pid" in
  ignore
    (prepare
       ~sets:[ "fixture", "fixture" ]
       ~settings:[ "builderPid", builder; "sleepPid", sleeper ]
       f
       (read "test/shared-plan-fixture/cancel.nix"));
  let active = cancel ~child:sleeper f "active-build" builder in
  let importing = f.dir / "import.pid" in
  let wrapper =
    wrapper
      f
      "import-wrapper"
      (sprintf
         {|case " $* " in
  *" copy --derivation "*) echo "$$" > %s; exec /bin/sleep 30 ;;
esac|}
         (Filename.quote importing))
  in
  let imports = cancel ~wrapper f "importing-plan" importing in
  [ "cancelledRuns", `Int 2
  ; "activeBuildProcessesChecked", `Int active
  ; "importProcessesChecked", `Int imports
  ; "survivingProcesses", `Int 0
  ]

let () = main scenario
