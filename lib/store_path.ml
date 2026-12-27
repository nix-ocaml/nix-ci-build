(* Nix can return either full paths or names relative to the local store. *)
let prefix =
  match Sys.getenv_opt "NIX_STORE_DIR" with
  | Some dir when not (Filename.is_relative dir) -> Filename.concat dir ""
  | _ -> "/nix/store/"

let is_store_path = String.starts_with ~prefix

let resolve path =
  if path = "" || not (Filename.is_relative path) then path else prefix ^ path
