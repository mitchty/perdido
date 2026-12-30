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

        # Same variants as perdido so it ships the same way, except every one
        # that isn't a Windows cross compile links with mold, which doesn't do
        # PE. On macOS that is mold's beta Mach-O linker.
        binaries = {
          hvmstress = {
            crate = ./crates/hvmstress;
            variants = {
              default = {
                cargoProfile = "release-fast";
                mold = true;
              };
              release = {
                cargoProfile = "release";
                rustflags = "-D warnings";
                mold = true;
              };
              small = {
                cargoProfile = "release-small";
                mold = true;
              };
              portable = {
                portable = true;
                cargoProfile = "release-small";
                mold = true;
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

          perdido = {
            variants = {
              default = {
                cargoProfile = "release-fast";
                mold = true;
              };
              release = {
                cargoProfile = "release";
                rustflags = "-D warnings";
                mold = true;

              };
              small = {
                cargoProfile = "release-small";
                mold = true;
              };
              portable = {
                portable = true;
                cargoProfile = "release-small";
                mold = true;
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
        };
      }
    );
}
