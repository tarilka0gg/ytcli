{
  description = "Light terminal YouTube player: video drawn in the terminal";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      each = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = each (pkgs: rec {
        default = ytcli;
        ytcli = pkgs.rustPlatform.buildRustPackage {
          pname = "ytcli";
          version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
          src = self;
          cargoLock = {
            lockFile = ./Cargo.lock;
            allowBuiltinFetchGit = true;
          };
          nativeBuildInputs = [ pkgs.pkg-config pkgs.makeWrapper ];
          buildInputs = [ pkgs.alsa-lib pkgs.aws-lc pkgs.sqlite ];
          # the tools it starts, and ALSA's way to PipeWire
          postInstall = ''
            wrapProgram $out/bin/yt \
              --prefix PATH : ${pkgs.lib.makeBinPath [ pkgs.ffmpeg pkgs.yt-dlp pkgs.deno ]} \
              --set-default ALSA_PLUGIN_DIR ${pkgs.pipewire}/lib/alsa-lib
          '';
          meta = {
            description = "Light terminal YouTube player: video drawn in the terminal";
            homepage = "https://github.com/tarilka0gg/ytcli";
            license = pkgs.lib.licenses.mit;
            mainProgram = "yt";
            platforms = systems;
          };
        };
      });
    };
}
