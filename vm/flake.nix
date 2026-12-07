{
  description = "The Linux system agent-wm's desktops run in on a Mac";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";
  # The Rust the repository asks for (see rust-version in the crates), not the release's own.
  inputs.rust-overlay.url = "github:oxalica/rust-overlay";
  inputs.rust-overlay.inputs.nixpkgs.follows = "nixpkgs";

  outputs = { self, nixpkgs, rust-overlay }:
    let
      system = "aarch64-linux";
      pkgs = import nixpkgs { inherit system; overlays = [ rust-overlay.overlays.default ]; };
      rust = pkgs.rust-bin.stable."1.100.0".minimal;
      # The harness itself, built from this repository: the guest runs the same program the Mac does.
      harness = (pkgs.makeRustPlatform { cargo = rust; rustc = rust; }).buildRustPackage {
        pname = "agent-harness";
        version = "0.1.0";
        src = pkgs.lib.fileset.toSource {
          root = ../.;
          fileset = pkgs.lib.fileset.unions [ ../Cargo.toml ../Cargo.lock ../crates ../wm/Cargo.toml ../wm/src ../macos ../src/rules ../extensions/context-hygiene ];
        };
        cargoLock.lockFile = ../Cargo.lock;
        cargoBuildFlags = [ "-p" "harness-cli" "--bin" "agent-harness" ];
        # The tests run where the harness is developed; this only packages it.
        doCheck = false;
      };
      guest = nixpkgs.lib.nixosSystem {
        inherit system;
        specialArgs = { inherit harness; };
        modules = [ ./guest.nix ];
      };
      build = guest.config.system.build;
      # The whole system as one read-only disk: every store path it needs, nothing else.
      store = pkgs.callPackage "${nixpkgs}/nixos/lib/make-squashfs.nix" {
        storeContents = [ build.toplevel ];
        comp = "zstd -Xcompression-level 6";
      };
    in {
      nixosConfigurations.guest = guest;
      # What the Mac side boots: a kernel, its first-stage ramdisk, the kernel's arguments and
      # the system disk.
      packages.${system}.default = pkgs.runCommand "agent-wm-guest" { } ''
        mkdir $out
        cp ${build.kernel}/Image $out/kernel
        cp ${build.initialRamdisk}/initrd $out/initrd
        cp ${store} $out/system.squashfs
        echo "init=${build.toplevel}/init ${toString guest.config.boot.kernelParams}" > $out/cmdline
      '';
    };
}
