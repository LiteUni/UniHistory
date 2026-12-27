{
  lib,
  pkgs,
  enableAfterchat ? true,
}: let
  version = (lib.importTOML ./Cargo.toml).workspace.package.version;
  workspaceCrates = builtins.attrNames cargoNix.workspaceMembers;
  crateDirFor = name:
    if lib.hasPrefix "unihistory-provider-" name
    then ./crates/providers + "/${lib.removePrefix "unihistory-provider-" name}"
    else ./crates + "/${name}";
  crateSrc = name: let
    crateDir = crateDirFor name;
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
    rootFeatures = lib.optionals enableAfterchat ["default"];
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
  cargoNix.workspaceMembers.unihistory-cli.build.overrideAttrs (old: {
    name = "unihistory-${version}";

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
      $out/bin/unihistory --version | grep -F "${version}"
      $out/bin/unihistory --help >/dev/null
      runHook postInstallCheck
    '';

    meta =
      old.meta
      // {
        description = "Keep coding agent conversations in one append-only history and continue them in any agent.";
        homepage = "https://github.com/LiteUni/UniHistory";
        license =
          if enableAfterchat
          then [
            lib.licenses.mit
            lib.licenses.agpl3Only
          ]
          else lib.licenses.mit;
        mainProgram = "unihistory";
        platforms = [
          "x86_64-linux"
          "aarch64-linux"
          "aarch64-darwin"
        ];
      };
  })
