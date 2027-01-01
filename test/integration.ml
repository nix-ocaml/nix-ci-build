open Fixture

let readers f =
  mkdir f.report;
  [ trace_path f, trace; events_path f, events ]

let reject_records f endings =
  List.iter
    (fun (path, reader) ->
       List.iter
         (fun ending ->
            write path ("{\"kind\":\"ready\"}\n" ^ ending);
            match reader f with
            | exception Yojson.Json_error _ -> ()
            | _ -> fail "%s accepted invalid JSONL ending %S" path ending)
         endings)
    (readers f)

let jsonl_tests test =
  test "live_partial_record_is_read_after_the_writer_completes_it" (fun f ->
    (* Control an actual writer at both boundaries. Even a complete JSON object
       remains invisible until its terminating newline is present. *)
    List.iter
      (fun (path, reader) ->
         let stage flag = path ^ "." ^ flag in
         let notify flag = write (stage flag) "" in
         let await flag =
           wait ~timeout:5. f flag (fun () -> Sys.file_exists (stage flag))
         in
         let writer () =
           Out_channel.with_open_bin path (fun oc ->
             let send bytes written proceed =
               output_string oc bytes;
               flush oc;
               notify written;
               ignore
                 (until ~timeout:5. proceed (fun () ->
                    if Sys.file_exists (stage proceed) then Some () else None))
             in
             send
               "{\"kind\":\"ready\"}\n{\"kind\":\"caf\xc3"
               "partial"
               "continue";
             send "\xa9\"}" "unterminated" "finish";
             output_char oc '\n')
         in
         let ready = `Assoc [ "kind", str "ready" ] in
         let during () =
           await "partial";
           check (reader f = [ ready ]) "Split UTF-8 was consumed early";
           notify "continue";
           await "unterminated";
           check (reader f = [ ready ]) "Unterminated record was consumed early";
           notify "finish"
         in
         check
           (with_child f ~timeout:5. ~during writer = Unix.WEXITED 0)
           "Writer failed";
         check
           (reader f = [ ready; `Assoc [ "kind", str "café" ] ])
           "Completed record missing")
      (readers f));
  test "live_readers_reject_malformed_complete_records" (fun f ->
    let stop = f.dir / "stop" in
    let during () =
      reject_records
        f
        (List.map
           (fun line -> line ^ "\n{\"partial\":")
           [ "{\"broken\":}"
           ; "{\"kind\":\"one\"}{\"kind\":\"two\"}"
           ; "{\"kind\":\"\xc3\"}"
           ; ""
           ]);
      write stop ""
    in
    check
      (with_child f ~timeout:5. ~during (fun () ->
         until ~timeout:5. "stop" (fun () ->
           if Sys.file_exists stop then Some () else None))
      = Unix.WEXITED 0)
      "Writer failed");
  test "finished_readers_reject_incomplete_records" (fun f ->
    check (with_child f Fun.id = Unix.WEXITED 0) "Writer failed";
    reject_records
      f
      [ "{\"partial\":"
      ; "{\"broken\":}\n"
      ; "{\"partial\":\"\xc3"
      ; "{\"kind\":\"\xc3\"}"
      ])

let () =
  Printexc.record_backtrace true;
  if Array.length Sys.argv < 3
  then
    failwith
      "usage: integration.exe PATH_TO_NIX_CI_BUILD PATH_TO_FAKE_TOOLS [FILTER \
       ...]";
  let filters =
    Array.sub Sys.argv 3 (Array.length Sys.argv - 3) |> Array.to_list
  in
  let total = ref 0
  and failed = ref 0 in
  let test name body =
    if filters = [] || List.exists (contains ("test_" ^ name)) filters
    then (
      incr total;
      try with_fixture name body with
      | exn ->
        incr failed;
        Printf.eprintf
          "FAIL test_%s\n%s\n%s\n%!"
          name
          (Printexc.to_string exn)
          (Printexc.get_backtrace ()))
  in
  jsonl_tests test;
  Reporting.tests test;
  Interactive_reports.tests test;
  Progress.tests test;
  Building.tests test;
  Cancellation.tests test;
  Finish_uploads.tests test;
  Planning.tests test;
  Cache_reuse.tests test;
  Printf.printf "%d integration tests, %d failed\n%!" !total !failed;
  if !failed <> 0 || !total = 0 then exit 1
