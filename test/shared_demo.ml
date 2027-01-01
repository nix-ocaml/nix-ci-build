open Test_support
open Shared_fixture

let prepare_demo () =
  let source = fresh (Sys.getenv "RUNNER_TEMP" / "shared-plan-fixture") in
  let ledger = Sys.getenv "LEDGER_DIR" / "builders.log" in
  let system = "x86_64-linux" in
  write (source / "flake.nix") (fixture ());
  configure_source source ~system ~ledger [];
  write_sets
    ~system
    ~runner:"ubuntu-latest"
    "demo-sets.json"
    source
    fixture_sets

(* Keep the compiler on the planner. Workers only need to compare their sorted
   ledger to the expected file shipped in the plan artifact. *)
let ledgers dir =
  let manifest = read_json (dir / "execution-plan.json") in
  let graph = member "graph" manifest in
  let destination = fresh (dir / "expected-builders") in
  let emit group =
    let id = string "id" group in
    check (Filename.basename id = id) "Unexpected group ID";
    let names =
      values "members" group
      |> List.map (fun drv -> string "name" (member drv graph))
      |> List.sort String.compare
    in
    if kind "shared" group
    then equal_paths names [ "opaque-shared-tool" ]
    else
      check
        (not (List.mem "opaque-shared-tool" names))
        "Consumer owns shared tool";
    write (destination / id) (String.concat "\n" names ^ "\n");
    names
  in
  equal_paths (List.concat_map emit (groups manifest)) expected

let () =
  match Sys.argv with
  | [| _; "prepare" |] -> prepare_demo ()
  | [| _; "ledgers"; dir |] -> ledgers dir
  | _ -> failwith "Expected prepare or ledgers PLAN"
