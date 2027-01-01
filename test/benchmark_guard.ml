(* Share the Nix JSON decoder with the builder, but check the expected work
   independently before letting a worker run. *)
open Test_support
module Plan = Nix_ci_build.Plan
module Paths = Set.Make (String)

let immutable_reference ref_ =
  let matches prefix n valid suffix =
    let start = String.length prefix in
    String.starts_with ~prefix ref_
    && String.length ref_ >= start + n
    && String.for_all valid (String.sub ref_ start n)
    && suffix (String.sub ref_ (start + n) (String.length ref_ - start - n))
  in
  matches
    "github:nix-ocaml/nix-overlays/"
    40
    (function '0' .. '9' | 'a' .. 'f' | 'A' .. 'F' -> true | _ -> false)
    (( = ) "")
  || matches
       "path:/nix/store/"
       32
       (function '0' .. '9' | 'a' .. 'z' -> true | _ -> false)
       (fun s ->
          String.length s > 1
          && s.[0] = '-'
          && String.for_all
               (function
                 | '0' .. '9'
                 | 'a' .. 'z'
                 | 'A' .. 'Z'
                 | '-' | '_' | '.' | '+' | '=' ->
                   true
                 | _ -> false)
               s)

let decode json =
  match Plan.of_yojson json with
  | Ok graph -> graph
  | Error message -> failwith message

let node graph path =
  match Plan.find graph path with
  | None -> fail "Missing recipe %s" path
  | Some node -> node

let selected graph (edge : Plan.edge) =
  let drv = node graph edge.drv_path in
  let outputs =
    if List.mem "*" edge.outputs then List.map fst drv.outputs else edge.outputs
  in
  if outputs = [] then fail "Empty output selection for %s" edge.drv_path;
  List.map
    (fun name ->
       match List.assoc_opt name drv.outputs with
       | Some (Some path) -> path
       | _ -> fail "Unresolved output %s^%s" edge.drv_path name)
    outputs

let missing graph roots available =
  let rec visit missing (edge : Plan.edge) =
    let paths = selected graph edge in
    if
      List.for_all (fun path -> Paths.mem path available) paths
      || Paths.mem edge.drv_path missing
    then missing
    else
      List.fold_left
        visit
        (Paths.add edge.drv_path missing)
        (node graph edge.drv_path).inputs
  in
  List.fold_left visit Paths.empty roots

let boundary graph withheld =
  Paths.fold
    (fun path acc ->
       List.fold_left
         (fun acc (edge : Plan.edge) ->
            if Paths.mem edge.drv_path withheld
            then acc
            else Paths.union acc (Paths.of_list (selected graph edge)))
         acc
         (node graph path).inputs)
    withheld
    Paths.empty

let self_test () =
  let prefix = "github:nix-ocaml/nix-overlays/" in
  let path = "path:/nix/store/" ^ String.make 32 'a' ^ "-source" in
  List.iter
    (fun s -> check (immutable_reference s) "Immutable source rejected")
    [ prefix ^ String.make 40 'a'; path ];
  List.iter
    (fun s -> check (not (immutable_reference s)) "Mutable source accepted")
    [ prefix ^ "master"; "path:/tmp/checkout"; path ^ "/../checkout" ];
  let parse json = decode (Json.from_string json) in
  let legacy =
    parse
      {|{"/nix/store/a-root.drv":{
    "name":"root","system":"x86_64-linux","inputDrvs":{},
    "outputs":{"out":{"path":"/nix/store/a-root"}}}}|}
  in
  let modern =
    parse
      {|{"version":3,"derivations":{"a-root.drv":{
    "name":"root","system":"x86_64-linux","inputs":{"drvs":{}},
    "outputs":{"out":{"hash":"fixed-output-hash","method":"flat"}},
    "env":{"out":"/nix/store/a-root"}}}}|}
  in
  check (Plan.nodes legacy = Plan.nodes modern) "Nix schema mismatch";
  let graph =
    parse
      {|{
    "/root.drv":{"inputDrvs":{"/shared.drv":["out"],"/compiler.drv":["out"]},"outputs":{"out":"/root"}},
    "/shared.drv":{"inputDrvs":{"/compiler.drv":["out"]},"outputs":{"out":"/shared","dev":"/shared-dev"}},
    "/compiler.drv":{"outputs":{"out":"/compiler"}},
    "/unresolved.drv":{"outputs":{"out":null}}}|}
  in
  let test ?(root = "/root.drv") ?(outputs = [ "out" ]) available expected =
    let work =
      missing
        graph
        [ Plan.{ drv_path = root; outputs } ]
        (Paths.of_list available)
    in
    equal_paths (Paths.elements work) expected
  in
  test [ "/compiler" ] [ "/root.drv"; "/shared.drv" ];
  test [ "/compiler"; "/shared" ] [ "/root.drv" ];
  test [ "/root" ] [];
  test [] [ "/root.drv"; "/shared.drv"; "/compiler.drv" ];
  test
    ~root:"/shared.drv"
    ~outputs:[ "out"; "dev" ]
    [ "/compiler"; "/shared" ]
    [ "/shared.drv" ];
  List.iter
    (fun root ->
       match
         missing
           graph
           [ Plan.{ drv_path = root; outputs = [ "out" ] } ]
           Paths.empty
       with
       | exception Failure _ -> ()
       | _ -> fail "Guard accepted missing work for %s" root)
    [ "/missing.drv"; "/unresolved.drv" ];
  print_endline "Bounded-work guard checks passed"
