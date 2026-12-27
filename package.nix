{
  lib,
  pkgs,
}: let
  version = (lib.importTOML ./Cargo.toml).workspace.package.version;
  workspaceCrates = builtins.attrNames cargoNix.workspaceMembers;
  crateSrc = name: let
    crateDir = ./crates + "/${name}";
  in
    lib.fileset.toSource {
      root = crateDir;
      fileset = lib.fileset.unions [
        (crateDir + "/Cargo.toml")
        (crateDir + "/src")
      ];
    };
  cargoNix = import ./Cargo.nix {
    inherit pkgs;
    defaultCrateOverrides =
      pkgs.defaultCrateOverrides
      // lib.genAttrs workspaceCrates (
        name: _: {
          RUSTC_BOOTSTRAP = 1;
          src = crateSrc name;
        }
      );
  };
in
  cargoNix.workspaceMembers.baton-cli.build.overrideAttrs (old: {
    name = "baton-${version}";

    # buildRustCrate's split "lib" output and the binary reference each other, a cycle Nix rejects
    outputs = ["out"];
    outputDev = ["out"];
    installPhase = ''
      runHook preInstall
      mkdir -p $out/bin
      cp -rP target/bin/* $out/bin/
      runHook postInstall
    '';

    doInstallCheck = true;
    installCheckPhase = ''
      runHook preInstallCheck
      $out/bin/baton --version | grep -F "${version}"
      $out/bin/baton --help >/dev/null
      runHook postInstallCheck
    '';

    meta =
      old.meta
      // {
        description = "Keep coding agent conversations in one append-only history and continue them in any agent.";
        homepage = "https://github.com/MZWNET/baton";
        license = lib.licenses.mit;
        mainProgram = "baton";
        platforms = [
          "x86_64-linux"
          "aarch64-linux"
          "aarch64-darwin"
        ];
      };
  })
