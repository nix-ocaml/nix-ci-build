module Json = Yojson.Safe
module J = Json.Util

let ( / ) = Filename.concat
let sprintf = Printf.sprintf
let fail fmt = Printf.ksprintf failwith fmt
let check condition message = if not condition then failwith message
let read path = In_channel.with_open_bin path In_channel.input_all

let write path data =
  Out_channel.with_open_bin path (fun oc -> output_string oc data)

let lines = String.split_on_char '\n'

let contains text part =
  match Str.search_forward (Str.regexp_string part) text 0 with
  | _ -> true
  | exception Not_found -> false

let includes text part =
  if not (contains text part) then fail "Missing %S in\n%s" part text

let excludes text part =
  if contains text part then fail "Unexpected %S in\n%s" part text

let line prefix part text =
  String.starts_with ~prefix text && contains text part

let expect_line text prefix part =
  if not (List.exists (line prefix part) (lines text))
  then fail "Missing %S line containing %S in\n%s" prefix part text

let rec index ?(i = 0) pred = function
  | [] -> failwith "No matching entry"
  | x :: xs -> if pred x then i else index ~i:(i + 1) pred xs

let count pred xs = List.fold_left (fun n x -> if pred x then n + 1 else n) 0 xs

let one = function
  | [ x ] -> x
  | xs -> fail "Expected one entry, got %d" (List.length xs)

let str s = `String s
let strings values = `List (List.map str values)
let member = J.member
let string key obj = J.to_string (member key obj)
let number key obj = J.to_number (member key obj)
let list key obj = J.to_list (member key obj)
let values key obj = List.map J.to_string (list key obj)
let is key value obj = member key obj = str value
let has key value obj = List.mem (str value) (list key obj)
let kind = is "kind"
let event = is "type"
let status = is "state"

let find key value entries =
  match List.find_opt (is key value) entries with
  | Some entry -> entry
  | None ->
    fail "Missing %s=%S in %s" key value (Json.to_string (`List entries))

let expect obj key expected =
  let actual = member key obj in
  if not (Json.equal actual expected && List.mem_assoc key (J.to_assoc obj))
  then
    fail
      "Expected %s=%s, got %s"
      key
      (Json.to_string expected)
      (Json.to_string actual)

let equal_paths actual expected =
  let sorted xs = strings (List.sort String.compare xs) in
  if sorted actual <> sorted expected
  then
    fail
      "Expected %s, got %s"
      (Json.to_string (sorted expected))
      (Json.to_string (sorted actual))

let distinct paths =
  check
    (List.sort_uniq String.compare paths |> List.length = List.length paths)
    "Duplicate paths"

let job snapshot attr =
  match List.find_opt (has "attrs" attr) (list "jobs" snapshot) with
  | Some job -> job
  | None -> fail "Missing job %S" attr

let check_state states obj =
  if not (List.mem (string "state" obj) states)
  then fail "Expected %s in %s" (String.concat "/" states) (Json.to_string obj)

let built = check_state [ "built"; "success"; "succeeded" ]
let cached_states = [ "cached"; "local"; "substituted" ]
let cached = check_state cached_states

let not_cached obj =
  check
    (not (List.mem (string "state" obj) cached_states))
    "Unexpected cache hit"

let environment ~unset vars =
  let keep binding =
    let key = String.sub binding 0 (String.index binding '=') in
    not (unset key || List.mem_assoc key vars)
  in
  let inherited = Array.to_list (Unix.environment ()) |> List.filter keep in
  Array.of_list (List.map (fun (k, v) -> k ^ "=" ^ v) vars @ inherited)

let exec_logged ?stderr ~env ~log = function
  | [] -> invalid_arg "empty command"
  | program :: _ as args ->
    let redirect path fd =
      let out =
        Unix.openfile path [ O_CREAT; O_WRONLY; O_TRUNC; O_CLOEXEC ] 0o600
      in
      Unix.dup2 out fd;
      Unix.close out
    in
    redirect log Unix.stdout;
    (match stderr with
    | None -> Unix.dup2 Unix.stdout Unix.stderr
    | Some path -> redirect path Unix.stderr);
    Unix.execvpe program (Array.of_list args) env

type process =
  { pid : int
  ; mutable status : Unix.process_status option
  }

let poll process =
  match process.status with
  | Some _ as result -> result
  | None ->
    (match Unix.waitpid [ WNOHANG ] process.pid with
    | 0, _ -> None
    | _, status ->
      process.status <- Some status;
      Some status)

let until ?(timeout = 15.) description probe =
  let deadline = Unix.gettimeofday () +. timeout in
  let rec loop () =
    match probe () with
    | Some value -> value
    | None ->
      if Unix.gettimeofday () >= deadline
      then fail "Timed out waiting for %s" description;
      Unix.sleepf 0.01;
      loop ()
  in
  loop ()

let terminate process =
  let kill_group signum =
    try Unix.kill (-process.pid) signum with
    | Unix.Unix_error (ESRCH, _, _) -> ()
  in
  if poll process = None
  then (
    kill_group Sys.sigterm;
    (try ignore (until ~timeout:5. "termination" (fun () -> poll process)) with
    | Failure _ -> ());
    (* A timed-out command may exit before its own children do. *)
    kill_group Sys.sigkill;
    if process.status = None then ignore (Unix.waitpid [] process.pid))

(* A separate session lets us send test signals to just the CLI, but clean up
   the entire group if a live assertion raises or a deadline expires. *)
let with_process ?(timeout = 15.) ~during child =
  flush_all ();
  match Unix.fork () with
  | 0 ->
    (try
       ignore (Unix.setsid ());
       child ();
       Unix._exit 0
     with
    | exn ->
      Printf.eprintf "Child failed: %s\n%!" (Printexc.to_string exn);
      Unix._exit 127)
  | pid ->
    let process = { pid; status = None } in
    Fun.protect
      ~finally:(fun () -> terminate process)
      (fun () ->
         during process;
         until ~timeout "child exit" (fun () -> poll process))

let rec mkdir path =
  if not (Sys.file_exists path)
  then (
    mkdir (Filename.dirname path);
    Unix.mkdir path 0o700)

let rec remove path =
  if (Unix.lstat path).st_kind = S_DIR
  then (
    (* Sources copied into a temporary Nix store are read-only. *)
    Unix.chmod path 0o700;
    Array.iter (fun name -> remove (path / name)) (Sys.readdir path);
    Unix.rmdir path)
  else Sys.remove path
