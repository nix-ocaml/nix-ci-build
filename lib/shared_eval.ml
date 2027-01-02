(* Give requests synthetic names so user-supplied set IDs never become Nix code.
   Keep quoted and other complex selectors with the flake parser. *)
type selection =
  { id : string
  ; flake : string
  ; mutable roots : Plan.edge list
  }

let selection id flake = { id; flake; roots = [] }

let split flake =
  let simple name =
    name <> ""
    && String.for_all name ~f:(function
      | 'a' .. 'z' | 'A' .. 'Z' | '0' .. '9' | '_' | '-' | '\'' -> true
      | _ -> false)
  in
  match String.split_on_char ~sep:'#' flake with
  | [ source; path ] when source <> "" ->
    let segments = String.split_on_char ~sep:'.' path in
    if List.for_all segments ~f:simple
    then
      Some
        ( source
        , String.concat
            ~sep:"."
            (List.map segments ~f:(Printf.sprintf "\"%s\"")) )
    else None
  | _ -> None

let batch selections =
  let paths = List.filter_map selections ~f:(fun s -> split s.flake) in
  match paths with
  | (source, _) :: _ :: _
    when List.length paths = List.length selections
         && List.for_all paths ~f:(fun (s, _) -> s = source) ->
    let fields =
      List.mapi paths ~f:(fun i (_, path) ->
        Printf.sprintf "set%d = flake.outputs.%s;" i path)
    in
    let select = "flake: { " ^ String.concat ~sep:" " fields ^ " }" in
    if String.length select > 65536
    then None
    else Some [ "--select"; select; "--flake"; source ]
  | _ -> None

(* One large request can retain every package scope and cache response until the
   slowest lookup returns. Interleave the input so related sets listed together
   do not all land on the same evaluator. *)
let schedule ~supports ~jobs selections =
  let single s = [ s ], [ "--flake"; s.flake ] in
  let n = List.length selections in
  let jobs = max 1 jobs in
  if n < 2 || (not (supports "--select")) || Option.is_none (batch selections)
  then 1, jobs, List.map selections ~f:single
  else
    let count = (n + 3) / 4 in
    let shards = Array.make count [] in
    List.iteri selections ~f:(fun i s ->
      let j = i mod count in
      shards.(j) <- s :: shards.(j));
    let batches =
      Array.to_list shards
      |> List.map ~f:(fun group ->
        match List.rev group with
        | [ s ] -> single s
        | sets -> sets, Option.get (batch sets))
    in
    let parallel = min jobs count in
    parallel, jobs / parallel, batches

let resolver selections =
  match selections with
  | [ selection ] -> fun attr -> selection, attr
  | _ ->
    let by_name = Hashtbl.create (List.length selections) in
    List.iteri selections ~f:(fun i set ->
      Hashtbl.add by_name ("set" ^ string_of_int i) set);
    fun attr ->
      let name, attr =
        match String.index_opt attr '.' with
        | None -> attr, ""
        | Some pos ->
          ( String.sub attr ~pos:0 ~len:pos
          , String.sub attr ~pos:(pos + 1) ~len:(String.length attr - pos - 1) )
      in
      (match Hashtbl.find_opt by_name name with
      | Some set -> set, attr
      | None -> failwith ("Unknown evaluator set " ^ name))

(* Nix's default includes https://cache.nixos.org/ even when callers also
   configure the same binary cache without its trailing slash. *)
let same_caches left right =
  let canonical uri =
    if
      (String.starts_with ~prefix:"https://" uri
      || String.starts_with ~prefix:"http://" uri)
      && String.ends_with ~suffix:"/" uri
      && not (String.contains uri '?')
    then String.sub uri ~pos:0 ~len:(String.length uri - 1)
    else uri
  in
  let keys stores =
    List.map stores ~f:canonical |> List.sort_uniq ~cmp:String.compare
  in
  keys left = keys right

(* A derivation can mix local and cached outputs. Only explicitly substitutable
   outputs can be assumed to exist on another machine. *)
let substitutions record =
  match Json.member "cacheStatus" record with
  | `String "cached" -> Json.strings (Json.member "neededSubstitutes" record)
  | _ -> []
