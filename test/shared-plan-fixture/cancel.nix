{
  outputs =
    { self }:
    let
      settings = import ./settings.nix;
    in
    {
      fixture.root = derivation {
        name = "cancellation-fixture";
        inherit (settings) system builderPid sleepPid;
        builder = "/bin/sh";
        args = [
          "-eu"
          "-c"
          ''
            printf '%s\n' "$$" > "$builderPid"
            /bin/sleep 30 &
            sleeper=$!
            printf '%s\n' "$sleeper" > "$sleepPid"
            wait "$sleeper"
            printf fixture-built > "$out"
          ''
        ];
      };
    };
}
