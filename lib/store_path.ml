(* Nix can return either full paths or names relative to the local store. *)
let prefix =
  match Sys.getenv_opt "NIX_STORE_DIR" with
  | Some dir when not (Filename.is_relative dir) -> Filename.concat dir ""
  | _ -> "/nix/store/"

let is_store_path = String.starts_with ~prefix

let resolve path =
  if path = "" || not (Filename.is_relative path) then path else prefix ^ path

(* Recovery takes paths from a report and passes them to nix copy --stdin. Only
   admit a single output basename, never an installable or a subpath. *)
let is_output path =
  let start = String.length prefix in
  let is_hash_char = function '0' .. '9' | 'a' .. 'z' -> true | _ -> false in
  let is_name_char = function
    | 'A' .. 'Z' | '+' | '-' | '.' | '_' | '?' | '=' -> true
    | c -> is_hash_char c
  in
  is_store_path path
  && String.length path > start + 33
  && path.[start + 32] = '-'
  && (not (String.ends_with ~suffix:".drv" path))
  && String.for_all (String.sub path ~pos:start ~len:32) ~f:is_hash_char
  && String.for_all
       (String.sub
          path
          ~pos:(start + 33)
          ~len:(String.length path - start - 33))
       ~f:is_name_char
