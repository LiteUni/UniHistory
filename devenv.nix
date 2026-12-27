{pkgs, ...}: {
  languages.rust = {
    enable = true;
    channel = "nightly";
    components = [
      "rustc"
      "cargo"
      "clippy"
      "rustfmt"
      "rust-analyzer"
      "rust-src"
    ];
    cranelift.enable = pkgs.stdenv.hostPlatform.isLinux;
    mold.enable = pkgs.stdenv.hostPlatform.isLinux;
  };

  git-hooks.hooks = {
    actionlint.enable = true;
    alejandra = {
      enable = true;
      excludes = ["^Cargo\\.nix$"];
    };
    deadnix = {
      enable = true;
      excludes = ["^Cargo\\.nix$"];
    };
    statix = {
      enable = true;
      excludes = ["^Cargo\\.nix$"];
    };
    rustfmt.enable = true;
    clippy.enable = true;
  };

  packages = [
    pkgs.actionlint
    pkgs.cargo-nextest
    pkgs.cargo-pretty
    pkgs.crate2nix
    pkgs.deadnix
    pkgs.git-lfs
    pkgs.sccache
    pkgs.statix
  ];

  files = let
    mcpServers.devenv = {
      command = "devenv";
      args = ["mcp"];
    };
  in {
    ".mcp.json".json = {inherit mcpServers;};
    ".agents/plugins/devenv/plugin.json".json.name = "devenv";
    ".agents/plugins/devenv/mcp_config.json".json = {inherit mcpServers;};
  };

  enterTest = ''
    rustc --version
    cargo --version
    cargo nextest --version
    git-lfs version
    sccache --version
    which cargo-pretty
    crate2nix --version
    actionlint --version
    alejandra --version
    deadnix --version
    statix --help >/dev/null
    rustfmt --version
    clippy-driver --version
    rust-analyzer --version
  '';
}
