(* Exercise the shipped adapter through the same file and argv interface as
   Actions. Only nix and nix-ci-build are stand-ins. *)
open Test_support
open Shared_fixture

(* Synthetic key bytes 0..63. *)
let secret =
  "test-cache:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4vMDEyMzQ1Njc4OTo7PD0+Pw=="

let public = "test-cache:ICEiIyQlJicoKSorLC0uLzAxMjM0NTY3ODk6Ozw9Pj8="
let store c name = "/nix/store/" ^ String.make 32 c ^ "-" ^ name
let shared = store 'a' "shared.drv"
let first = store 'b' "first.drv"
let second = store 'c' "second.drv"
let out = store 'a' "shared"
let dev = store 'a' "shared-dev"
let boundary = store 'd' "dependency"
let other = store 'f' "other-dependency"
let common = store 'g' "common"
let builder = store 'h' "builder"
let host = "x86_64-linux"
let cache = "https://cache.example"
let unavailable = "https://unavailable.example"
let assoc fields = `Assoc fields

let set key value obj =
  assoc ((key, value) :: List.remove_assoc key (J.to_assoc obj))

let config ?(reads = [ cache ]) ?(limits = []) ?(key = public) () =
  let selection id = assoc [ "id", str id; "flake", str (".#" ^ id) ] in
  assoc
    [ "sets", `List [ selection "first"; selection "second" ]
    ; ( "cache"
      , assoc
          [ "read", strings reads
          ; "write", str "s3://build-cache?region=us-east-1"
          ; "publicKeys", strings [ key ]
          ] )
    ; "limits", assoc limits
    ]

let group id members consumers needs paths =
  assoc
    [ "id", str id
    ; "kind", str (if id = "shared" then "shared" else "package")
    ; "system", str host
    ; "members", strings members
    ; "consumers", strings consumers
    ; "needs", strings needs
    ; "requiredPaths", strings paths
    ]

let producer = group "shared" [ shared ] [ "first"; "second" ] [] []
let left = group "first" [ first ] [ "first" ] [ "shared" ] [ out ]
let right = group "second" [ second ] [ "second" ] [ "shared" ] [ dev ]

let manifest ?(cached = []) groups =
  let node outputs = assoc [ "outputs", assoc outputs ] in
  assoc
    [ "version", `Int 1
    ; "cachedPaths", strings cached
    ; ( "graph"
      , assoc
          [ shared, node [ "out", str out; "dev", str dev ]
          ; first, node [ "out", str (store 'b' "first") ]
          ; second, node [ "out", str (store 'c' "second") ]
          ] )
    ; ( "plan"
      , assoc
          [ ( "requests"
            , `List
                [ assoc [ "id", str "first" ]; assoc [ "id", str "second" ] ] )
          ; "groups", `List groups
          ] )
    ]

let diamond = manifest [ producer; left; right ]

let signed uri =
  let i = Str.search_forward (Str.regexp_string "secret-key=") uri 0 in
  let pos = i + String.length "secret-key=" in
  let key =
    String.sub uri pos (String.length uri - pos)
    |> Str.global_substitute (Str.regexp "%[0-9a-fA-F][0-9a-fA-F]") (fun s ->
      let hex = String.sub (Str.matched_string s) 1 2 in
      String.make 1 (Char.chr (int_of_string ("0x" ^ hex))))
  in
  check ((Unix.stat key).st_perm = 0o600) "Unexpected signing-key permissions";
  check
    ((Unix.stat (Filename.dirname key)).st_perm = 0o700)
    "Unexpected signing-directory permissions";
  check (String.trim (read key) = secret) "Wrong signing key";
  check
    (not (String.starts_with ~prefix:(Sys.getcwd () / "plan") key))
    "Secret in plan";
  write "key-path" key;
  if Sys.getenv_opt "FAIL_COPY" = Some "1" then exit 43

let fake program args =
  let argv = String.concat " " (program :: args) in
  check
    (Sys.getenv_opt "NIX_CACHE_SIGNING_KEY" = None)
    "Secret inherited by child";
  check (not (contains argv secret)) "Secret in argv";
  Out_channel.with_open_gen [ Open_creat; Open_append ] 0o600 "calls" (fun oc ->
    output_string oc (argv ^ "\n"));
  let print obj = print_endline (Json.to_string obj) in
  let size n = assoc [ "narSize", `Int n ] in
  match program, args with
  | "nix", [ "eval"; "--impure"; "--raw"; "--expr"; "builtins.currentSystem" ]
    ->
    print_endline host
  | "nix", [ "eval"; "--raw"; "--apply"; "value: value.drvPath"; ref_ ] ->
    print_endline
      (List.assoc ref_ [ ".#first", first; "github:owner/repo", second ])
  | "nix", "build" :: _ -> print_endline builder
  | "nix", [ "path-info"; "--recursive"; "--json"; path ] ->
    print (assoc [ path, size 100 ])
  | "nix", [ "path-info"; "--store"; uri; "--recursive"; "--json"; path ] ->
    if uri = unavailable then exit 1;
    if Sys.getenv_opt "INCOMPLETE" = Some "1"
    then print (assoc [ path, `Null ])
    else print (assoc [ path, size 30; common, size 100 ])
  | "nix", [ "copy"; "--to"; uri; _ ] -> signed uri
  | "nix", [ "copy"; "--from"; _; _ ] -> ()
  | "nix-ci-build", "--plan-sets" :: _ ->
    check
      (Sys.getenv_opt "GITHUB_OUTPUT" = None)
      "Planner inherited job outputs";
    write "plan/execution-plan.json" (read "manifest")
  | "nix-ci-build", "--execute-plan" :: _ ->
    let uri = List.nth args (1 + index (( = ) "--copy-to") args) in
    includes uri "s3://build-cache?region=us-east-1&secret-key=";
    signed uri
  | "nix-ci-build", "--aggregate-plan" :: _ ->
    let status = Sys.getenv "OBSERVED_STATUS" in
    write_json
      "aggregate/aggregate.json"
      (assoc [ "status", str status; "evidence", str "retained" ]);
    write "aggregate/index.html" ("observed HTML: " ^ status);
    write "aggregate/summary.md" ("Observed build status: " ^ status)
  | _ -> fail "Unexpected invocation: %s" argv

let run ?error ?(extra = []) config args =
  write_json "config" config;
  List.iter (fun name -> write name "") [ "calls"; "output"; "env"; "path" ];
  let dir = Sys.getcwd () in
  let env =
    Array.of_list
      (List.map
         (fun (k, v) -> k ^ "=" ^ v)
         (extra
         @ List.filter
             (fun (k, _) -> not (List.mem_assoc k extra))
             [ "PATH", dir
             ; "RUNNER_TEMP", dir
             ; "GITHUB_OUTPUT", dir / "output"
             ; "GITHUB_ENV", dir / "env"
             ; "GITHUB_PATH", dir / "path"
             ; "NIX_CACHE_SIGNING_KEY", secret
             ; "NIX_CI_BUILD_RUN_ID", "github:owner/repo:123:build"
             ; "NIX_CI_BUILD_ATTEMPT_ID", "2"
             ; "NIX_CI_BUILD_STAGE_RESULTS", "{}"
             ; "OBSERVED_STATUS", "success"
             ]))
  in
  let cmd = [ Sys.argv.(1); "-B"; Sys.argv.(2); "--config"; "config" ] @ args in
  let status =
    with_process ~during:ignore (fun () -> exec_logged ~env ~log:"log" cmd)
  in
  let log = read "log" in
  (match error, status with
  | None, WEXITED 0 -> ()
  | Some msg, WEXITED n when n <> 0 -> includes log msg
  | _ ->
    fail
      "Unexpected result for %s with %s\n%s"
      (String.concat " " args)
      (Json.to_string config)
      log);
  List.iter
    (fun path ->
       check (not (contains (read path) secret)) ("Secret in " ^ path))
    [ "log"; "output"; "env"; "calls" ];
  if Sys.file_exists "key-path"
  then (
    let path = read "key-path" in
    check
      (not (Sys.file_exists (Filename.dirname path)))
      "Signing directory was retained";
    Sys.remove "key-path")

let bounds () = read_json "plan/workflow-bounds.json"

let plan ?error ?extra ?(selected = diamond) config =
  write_json "manifest" selected;
  let matrices = "plan/workflow-matrices.json" in
  if Sys.file_exists matrices then Sys.remove matrices;
  run ?error ?extra config [ "plan"; "--system"; host ];
  match error with
  | Some _ ->
    expect (bounds ()) "status" (str "failed");
    check
      (read "output" = "" && not (Sys.file_exists matrices))
      "Failed guard emitted matrix"
  | None ->
    expect (bounds ()) "status" (str "success");
    includes (read "output") "has-shared<<";
    excludes (read "plan/workflow-config.json") secret

let configure () =
  let cfg =
    config ()
    |> set "timeoutMinutes" (`Int 20)
    |> set "nixConfig" (str "sandbox = false\n")
    |> set
         "runners"
         (assoc [ "aarch64-linux", strings [ "self-hosted"; "ARM64" ] ])
  in
  run cfg [ "configure" ];
  includes (read "output") "timeout-minutes<<";
  includes (read "output") "\n20\n";
  List.iter
    (includes (read "env"))
    [ "sandbox = false"
    ; "https://cache.thalheim.io"
    ; "cache.thalheim.io-1:R7msbosLEZKrxk/lKxf9BTjOOH7Ax3H0Qj0/6wiHOgc="
    ; "require-sigs = true"
    ; "always-allow-substitutes = false"
    ];
  plan cfg;
  let saved = read_json "plan/workflow-config.json" in
  plan saved;
  check
    (Json.equal saved (read_json "plan/workflow-config.json"))
    "Config round trip";
  run (config ()) [ "configure" ];
  includes (read "output") "\n360\n";
  let invalid cfg =
    run ~error:"ValueError" cfg [ "configure" ];
    check (read "calls" = "") "Invalid config reached Nix"
  in
  let reject key value = invalid (set key value (config ())) in
  List.iter (reject "timeoutMinutes") [ `Int 0; `Int 361; `Bool true ];
  List.iter
    (fun pair -> reject "limits" (assoc [ pair ]))
    [ "maxBuilds", `Bool true
    ; "maxBoundaryNarBytes", `Int (-1)
    ; "allowedDerivations", strings [ "/nix/store/invalid.drv" ]
    ];
  let entry = assoc [ "id", str "same"; "flake", str ".#a" ] in
  reject "sets" (`List [ entry; set "flake" (str ".#b") entry ]);
  List.iter
    (fun labels -> reject "runners" (assoc [ "aarch64-linux", labels ]))
    [ `List []; `List [ `Int 4 ] ];
  reject "unexpected" (`Bool true);
  List.iter
    (fun s -> reject "nixConfig" (str s))
    [ "require-sigs = false"
    ; "include /private/file"
    ; "access-tokens = github.com=private"
    ; "extra-secret-key-files = /private/file"
    ; "extra-substituters = https://user:private@cache.example"
    ];
  List.iter
    (fun uri -> invalid (config ~reads:[ uri ] ()))
    [ "https://user:private@cache.example"
    ; "s3://cache?secret-key=private"
    ; "https://cache.example?token=private"
    ; "https://cache.example\nsetting=value"
    ]

let matrices () =
  let selected =
    manifest
      ~cached:[ boundary ]
      [ producer; group "first" [ first ] [ "first" ] [] [ boundary ]; right ]
  in
  let outputs () = read_json "plan/workflow-matrices.json" in
  plan ~selected (config ());
  let check_matrix name expected =
    let obj = outputs () in
    expect obj ("has-" ^ name) (`Bool true);
    equal_paths
      (list "include" (member name obj) |> List.map (string "group"))
      expected
  in
  check_matrix "shared" [ "shared" ];
  check_matrix "independent" [ "first" ];
  check_matrix "packages" [ "second" ];
  let foreign system =
    manifest [ producer; left; set "system" (str system) right ]
  in
  plan ~selected:(foreign "aarch64-linux") (config ());
  check_matrix "packages" [ "first"; "second" ];
  expect
    (member "bootstrap" (outputs ()))
    "include"
    (`List
        [ assoc
            [ "system", str "aarch64-linux"; "runner", str "ubuntu-24.04-arm" ]
        ]);
  plan
    ~error:"configure a runner"
    ~selected:(foreign "x86_64-darwin")
    (config ());
  plan ~selected:(manifest []) (config ());
  List.iter
    (fun name -> expect (outputs ()) ("has-" ^ name) (`Bool false))
    [ "bootstrap"; "independent"; "shared"; "packages" ]

let guards () =
  write_json
    "plan/bootstrap.json"
    (assoc [ "status", str "success"; "toolPath", str builder ]);
  let limit k v = config ~limits:[ k, v ] () in
  plan (limit "maxBuilds" (`Int 3));
  expect (read_json "plan/bootstrap.json") "status" (str "success");
  expect (bounds ()) "ownedDerivations" (strings [ shared; first; second ]);
  expect (bounds ()) "cachedBoundaryPaths" (`List []);
  plan ~error:"maxBuilds" (limit "maxBuilds" (`Int 2));
  plan
    ~error:"allowedDerivations"
    (limit "allowedDerivations" (strings [ shared; first ]));
  let duplicate = set "members" (strings [ first; shared ]) left in
  plan
    ~error:"multiple owners"
    ~selected:(manifest [ producer; duplicate; right ])
    (config ());
  let required paths = set "requiredPaths" (strings paths) producer in
  let selected = manifest [ required [ boundary ]; left; right ] in
  plan ~selected ~error:"boundary" (config ());
  let selected = manifest ~cached:[ boundary ] (groups selected) in
  plan ~selected (config ());
  expect (bounds ()) "cachedBoundaryPaths" (strings [ boundary ]);
  let budget n = limit "maxBoundaryNarBytes" (`Int n) in
  plan ~selected ~error:"maxBoundaryNarBytes" (budget 100);
  expect (bounds ()) "boundaryNarBytes" (`Int 130);
  plan
    ~selected
    ~extra:[ "INCOMPLETE", "1" ]
    ~error:"complete cached closure"
    (budget 500);
  let selected =
    manifest
      ~cached:[ boundary; other ]
      [ required [ boundary; other ]; left; right ]
  in
  plan
    ~selected
    (config
       ~reads:[ unavailable; cache ]
       ~limits:[ "maxBoundaryNarBytes", `Int 160 ]
       ());
  expect (bounds ()) "boundaryNarBytes" (`Int 160);
  includes (read "calls") unavailable;
  (* A producer owning dev does not cover the cached out for another group. *)
  let sibling =
    [ set "needs" (`List []) left
    ; group "second" [ shared; second ] [ "second" ] [] []
    ]
  in
  plan ~selected:(manifest sibling) ~error:"boundary" (config ());
  plan
    ~selected:(manifest ~cached:[ out ] sibling)
    ~error:"maxBoundaryNarBytes"
    (budget 0);
  expect (bounds ()) "cachedBoundaryPaths" (strings [ out ]);
  includes (read "calls") out

let signing () =
  let export ?error ?extra cfg =
    run
      ?error
      ?extra
      cfg
      [ "bootstrap"
      ; "export"
      ; "--report"
      ; "plan"
      ; "--flake"
      ; "path:/builder#default"
      ]
  in
  let cfg = config () in
  export cfg;
  includes (read "calls") "nix copy --to file://";
  check (String.trim (read "tool/system") = host) "Wrong builder host";
  check (String.trim (read "path") = builder / "bin") "Wrong builder path";
  expect (read_json "plan/bootstrap.json") "status" (str "success");
  excludes (read "plan/bootstrap.json") secret;
  run cfg [ "bootstrap"; "import"; "--report"; "report" ];
  includes (read "calls") "nix copy --from file://";
  export ~extra:[ "FAIL_COPY", "1" ] ~error:"exit status 43" cfg;
  expect (read_json "plan/bootstrap.json") "status" (str "failed");
  export
    ~extra:[ "RUNNER_TEMP", Sys.getcwd () / "plan" ]
    ~error:"outside uploaded"
    cfg;
  export
    ~extra:[ "NIX_CACHE_SIGNING_KEY", "" ]
    ~error:"NIX_CACHE_SIGNING_KEY"
    cfg;
  excludes (read "calls") "nix build";
  expect (read_json "plan/bootstrap.json") "status" (str "failed");
  export ~error:"does not match" (config ~key:("other-" ^ public) ());
  excludes (read "calls") "nix build"

let workers () =
  let cfg =
    config
      ~limits:
        [ ( "allowedDerivations"
          , strings [ shared; ".#first"; "github:owner/repo" ] )
        ]
      ()
  in
  plan cfg;
  expect (bounds ()) "allowedDerivations" (strings [ shared; first; second ]);
  let evals =
    read_lines "calls" |> List.filter (String.starts_with ~prefix:"nix eval")
  in
  equal_paths
    evals
    (List.map
       (fun s -> "nix eval --raw --apply value: value.drvPath " ^ s)
       [ ".#first"; "github:owner/repo" ]);
  let execute ?error cfg =
    run ?error cfg [ "execute"; "--group"; "first" ];
    if Option.is_some error
    then check (read "calls" = "") "Rejected worker invoked a command"
  in
  execute cfg;
  let call = one (read_lines "calls") in
  includes call "nix-ci-build --execute-plan";
  let saved = bounds () in
  let change key v = write_json "plan/workflow-bounds.json" (set key v saved) in
  change "status" (str "failed");
  execute ~error:"bounds did not pass" cfg;
  change "ownedDerivations" (strings [ first; second ]);
  execute ~error:"differs from its planning bounds" cfg;
  execute ~error:"configuration differs" (set "timeoutMinutes" (`Int 20) cfg);
  let cfg = config ~limits:[ "maxBoundaryNarBytes", `Int 100 ] () in
  plan cfg;
  write_json
    "plan/workflow-bounds.json"
    (set "boundaryNarBytes" (`Int 101) (bounds ()));
  write_json
    "plan/boundary-closure.json"
    (assoc [ boundary, assoc [ "narSize", `Int 101 ] ]);
  execute ~error:"boundary exceeds" cfg

let aggregate () =
  let cfg = config () in
  let render ?error ?(stage = "success") observed expected =
    let stages =
      assoc
        [ "plan", str "success"
        ; "shared", str stage
        ; "packages", str "skipped"
        ]
    in
    run
      ?error
      ~extra:
        [ "NIX_CI_BUILD_STAGE_RESULTS", Json.to_string stages
        ; "OBSERVED_STATUS", observed
        ]
      cfg
      [ "aggregate" ];
    expect (read_json "aggregate/aggregate.json") "status" (str observed);
    expect (read_json "aggregate/workflow-status.json") "status" (str expected)
  in
  plan cfg;
  List.iter
    (fun status -> render ~error:"combined report" status "failed")
    [ "failed"; "incomplete" ];
  render
    ~error:"stages failed or were cancelled"
    ~stage:"cancelled"
    "success"
    "failed";
  includes (read "aggregate/index.html") "observed HTML: success";
  includes (read "aggregate/summary.md") "Workflow failed";
  includes (read "aggregate/summary.md") "shared (cancelled)";
  includes
    (read "aggregate/observed-summary.md")
    "Observed build status: success";
  plan ~selected:(manifest []) cfg;
  render ~stage:"skipped" "success" "success"

let () =
  match Filename.basename Sys.argv.(0) with
  | ("nix" | "nix-ci-build") as tool ->
    fake tool (List.tl (Array.to_list Sys.argv))
  | _ ->
    let exe = Unix.realpath Sys.executable_name
    and cwd = Sys.getcwd () in
    Sys.argv.(1) <- Unix.realpath Sys.argv.(1);
    Sys.argv.(2) <- Unix.realpath Sys.argv.(2);
    List.iter
      (fun (name, test) ->
         let dir = temp_dir "workflow-test-" in
         Fun.protect
           ~finally:(fun () ->
             Sys.chdir cwd;
             remove dir)
           (fun () ->
              Sys.chdir dir;
              List.iter (Unix.symlink exe) [ "nix"; "nix-ci-build" ];
              test ();
              Printf.printf "GitHub adapter %s passed\n%!" name))
      [ "configuration", configure
      ; "matrices", matrices
      ; "guards", guards
      ; "signing", signing
      ; "workers", workers
      ; "aggregate", aggregate
      ]
