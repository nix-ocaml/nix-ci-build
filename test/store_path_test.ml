open Nix_ci_build

let check condition message = if not condition then failwith message

let () =
  let store = "/tmp/test-nix-store/" in
  let drv = store ^ "shared.drv" in
  check
    (Plan.normalize_drv_path "shared.drv^dev" = drv)
    "The plan must resolve relative derivation names against NIX_STORE_DIR";
  check (Plan.normalize_drv_path drv = drv) "Duplicated store prefix";
  let metadata =
    Yojson.Safe.from_string {|{"app":{"references":["shared"]}}|}
  in
  (match Backend.path_infos metadata with
  | [ (path, info) ] ->
    check
      (path = store ^ "app" && info.references = [ store ^ "shared" ])
      "Cache queries and plans must resolve paths in the same store"
  | _ -> failwith "Expected one cache result");
  let diagnostic =
    Printf.sprintf "error: builder for '%s' failed with exit code 1" drv
  in
  check
    (Activity.failed_derivations diagnostic = [ drv ])
    "Missing failure for the configured store";
  check
    (Backend.missing_diagnostic
       ("error: path '" ^ store ^ "absent' is not valid"))
    "Missing path in the configured store"
