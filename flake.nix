{
  description = "perdido the missing repo for stuff";
  inputs = {
    flakelight.url = "github:nix-community/flakelight";
    flakelight-rust.url = "github:mitchty/flakelight-rust";
  };
  outputs =
    {
      self,
      flakelight,
      flakelight-rust,
      ...
    }:
    flakelight ./. (
      { lib, ... }:
      {
        imports = [ flakelight-rust.flakelightModules.default ];
        inputs.self = self;

        systems = [
          "x86_64-linux"
          "aarch64-linux"
          "aarch64-darwin"
        ];

        fileset = lib.fileset.unions [
          (lib.fileset.fileFilter (f: f.hasExt "rs" || f.name == "Cargo.toml") ./.)
          (./. + /Cargo.lock)
          ./deny.toml
        ];

        defaultBinary = "perdido";

        binaries.perdido = {
          variants = {
            default.cargoProfile = "release-fast";
            release = {
              cargoProfile = "release";
              rustflags = "-D warnings";
            };
            small.cargoProfile = "release-small";
            portable = {
              portable = true;
              cargoProfile = "release-small";
            };

            windows = {
              cargoProfile = "release";
              target = "x86_64-pc-windows-gnu";
              systems = [
                "x86_64-linux"
                "aarch64-linux"
              ];
            };
          };
        };
      }
    );
}
