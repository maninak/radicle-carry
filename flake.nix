{
  # The reference reproducible build, producing the same bytes on any machine. Nothing here has
  # been built yet: it turns on with the rest of the release pipeline when rad-carry is first
  # published (0.1, after multi-device leaves Labs), and the first build may need the native
  # inputs below adjusted, since the `radicle` crate pulls in C (libgit2, sqlite).
  description = "Land a Radicle merge you signed on another device, from the computer that holds your key";

  # Pinned by revision, so two builds agree without a flake.lock
  inputs.nixpkgs.url = "git+https://github.com/NixOS/nixpkgs?ref=master&rev=0e251e24a4f24e036a084b6b4b2d2491af4167f4&shallow=1";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forEach = nixpkgs.lib.genAttrs systems;
      pkgsFor = system: nixpkgs.legacyPackages.${system};
      manifest = (nixpkgs.lib.importTOML ./Cargo.toml).package;
    in
    {
      packages = forEach (
        system:
        let
          pkgs = pkgsFor system;
        in
        {
          default = self.packages.${system}.rad-carry;

          rad-carry = pkgs.rustPlatform.buildRustPackage {
            pname = manifest.name;
            inherit (manifest) version;
            src = self;
            cargoLock.lockFile = ./Cargo.lock;

            # The `radicle` crate's C (libgit2, sqlite) builds from source through its -sys
            # crates, so nothing differs between hosts. TODO: confirm on the first nix build
            # that no system library is wanted here (pkg-config, openssl, zlib).
            nativeBuildInputs = [ pkgs.installShellFiles ];

            # The unit tests, the shared rule cases among them. `tests/two_nodes.sh` starts real
            # radicle-node processes, so it runs outside the sandbox.
            nativeCheckInputs = [ pkgs.git ];

            postInstall = ''
              # A real file, because installManPage reads the section number off the filename
              # and a process substitution is /dev/fd/63
              $out/bin/rad-carry man > "$TMPDIR/rad-carry.1"
              installManPage "$TMPDIR/rad-carry.1"
              installShellCompletion --cmd rad-carry \
                --bash <($out/bin/rad-carry completions bash) \
                --fish <($out/bin/rad-carry completions fish) \
                --zsh  <($out/bin/rad-carry completions zsh)
            '';

            meta = {
              inherit (manifest) description;
              # homepage = "";
              license = with pkgs.lib.licenses; [
                mit
                asl20
              ];
              mainProgram = "rad-carry";
              platforms = pkgs.lib.platforms.unix;
            };
          };
        }
      );

      devShells = forEach (
        system:
        let
          pkgs = pkgsFor system;
        in
        {
          default = pkgs.mkShell {
            packages = [
              pkgs.cargo
              pkgs.rustc
              pkgs.clippy
              pkgs.rustfmt
              pkgs.just
              pkgs.git
              pkgs.lintian
              pkgs.dpkg
            ];
          };
        }
      );

      # `nix flake check` builds the package and runs its tests, and on x86_64-linux boots a
      # node with the NixOS module and checks rad-carry is tied to it
      checks = forEach (
        system:
        { inherit (self.packages.${system}) rad-carry; }
        // nixpkgs.lib.optionalAttrs (system == "x86_64-linux") {
          module = import ./nix/module-test.nix {
            pkgs = pkgsFor system;
            module = self.nixosModules.default;
          };
        }
      );

      nixosModules.default = import ./nix/module.nix self;

      apps = forEach (system: {
        default = {
          type = "app";
          program = "${self.packages.${system}.rad-carry}/bin/rad-carry";
        };
      });

      formatter = forEach (system: (pkgsFor system).nixfmt-rfc-style);
    };
}
