{
  description = "dspctl: FOSS network control for ALLDSP/ALLControl amplifiers (Sinbosen D4-3500 and relatives)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    crane.url = "github:ipetkov/crane";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, flake-utils, crane, rust-overlay }:
    {
      # `pkgs.dspctl` for NixOS / Home Manager configurations.
      overlays.default = final: prev: {
        dspctl = self.packages.${prev.stdenv.hostPlatform.system}.dspctl;
      };

      # Home Manager: `programs.dspctl.enable = true;`
      homeManagerModules.default = import ./nix/home-manager.nix self;
      homeModules.default = self.homeManagerModules.default;
    }
    // flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ (import rust-overlay) ];
          config = {
            allowUnfree = true; # Android SDK
            android_sdk.accept_license = true;
          };
        };
        lib = pkgs.lib;

        androidTargets = [ "aarch64-linux-android" "armv7-linux-androideabi" "x86_64-linux-android" ];

        rustToolchain = pkgs.rust-bin.stable.latest.default.override {
          extensions = [ "rust-src" "rust-analyzer" "clippy" "rustfmt" ];
        };
        rustToolchainAndroid = pkgs.rust-bin.stable.latest.default.override {
          extensions = [ "rust-src" "rust-analyzer" "clippy" "rustfmt" ];
          targets = androidTargets;
        };

        craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;

        # Libraries the Slint winit/femtovg backend dlopens at runtime.
        guiRuntimeLibs = with pkgs; [
          wayland
          libxkbcommon
          libGL
          vulkan-loader
          fontconfig
          freetype
          libx11
          libxcursor
          libxi
          libxrandr
        ];

        src = lib.cleanSourceWith {
          src = ./.;
          filter = path: type:
            (craneLib.filterCargoSources path type)
            || (lib.hasSuffix ".slint" path)
            || (lib.hasInfix "/assets/" path)
            || (lib.hasInfix "/testdata/" path)
            || (lib.hasInfix "/docs/" path && lib.hasSuffix ".md" path);
        };

        commonArgs = {
          inherit src;
          pname = "dspctl-workspace";
          version = "0.1.0";
          strictDeps = true;
          nativeBuildInputs = with pkgs; [ pkg-config ];
          buildInputs = with pkgs; [ fontconfig freetype libxkbcommon wayland ];
        };

        cargoArtifacts = craneLib.buildDepsOnly commonArgs;

        mkBin = name: craneLib.buildPackage (commonArgs // {
          inherit cargoArtifacts;
          pname = name;
          cargoExtraArgs = "-p ${name}";
          doCheck = false; # tests run once in checks.tests
        });

        # CLI with man page and shell completions generated from clap.
        dspctl-cli = (mkBin "dspctl").overrideAttrs (old: {
          nativeBuildInputs = (old.nativeBuildInputs or [ ]) ++ [ pkgs.installShellFiles ];
          postInstall = (old.postInstall or "") + lib.optionalString (pkgs.stdenv.buildPlatform.canExecute pkgs.stdenv.hostPlatform) ''
            $out/bin/dspctl manpage > dspctl.1
            installManPage dspctl.1
            installShellCompletion --cmd dspctl \
              --bash <($out/bin/dspctl completions bash) \
              --zsh <($out/bin/dspctl completions zsh) \
              --fish <($out/bin/dspctl completions fish)
            mkdir -p $out/share/doc/dspctl
            cp ${./docs/cli-guide.md} $out/share/doc/dspctl/cli-guide.md
            cp ${./docs/setup-files.md} $out/share/doc/dspctl/setup-files.md
          '';
          meta = (old.meta or { }) // { mainProgram = "dspctl"; };
        });
        dspctl-sim = mkBin "dspctl-sim";
        dspctl-app-unwrapped = mkBin "dspctl-app";
        dspctl-app = pkgs.symlinkJoin {
          name = "dspctl-app";
          paths = [ dspctl-app-unwrapped ];
          nativeBuildInputs = [ pkgs.makeWrapper ];
          postBuild = ''
            wrapProgram $out/bin/dspctl-app \
              --prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath guiRuntimeLibs}
          '';
          meta.mainProgram = "dspctl-app";
        };

        desktopItem = pkgs.makeDesktopItem {
          name = "dspctl";
          desktopName = "dspctl";
          genericName = "Amplifier DSP control";
          comment = "Control ALLDSP-based amplifiers (Sinbosen D4-3500)";
          exec = "dspctl-app";
          icon = "audio-card";
          categories = [ "AudioVideo" "Audio" ];
        };

        # Everything: GUI (dspctl-app), CLI (dspctl, man page, completions),
        # simulator (dspctl-sim), desktop entry.
        dspctl = pkgs.symlinkJoin {
          name = "dspctl-0.1.0";
          paths = [ dspctl-cli dspctl-app dspctl-sim desktopItem ];
          meta = {
            description = "FOSS network control for ALLDSP amplifiers (Sinbosen D4-3500)";
            homepage = "https://github.com/dataO1/dspctl";
            license = lib.licenses.gpl3Plus;
            mainProgram = "dspctl";
            platforms = lib.platforms.linux ++ lib.platforms.darwin;
          };
        };

        # Android SDK + NDK r30 (Slint's prebuilt Skia needs the r30 libc++).
        androidComposition = pkgs.androidenv.composeAndroidPackages {
          platformVersions = [ "35" ];
          buildToolsVersions = [ "35.0.0" ];
          includeNDK = true;
          ndkVersions = [ "30.0.16248370" ];
          abiVersions = [ "arm64-v8a" "x86_64" ];
          includeEmulator = false;
          includeSystemImages = false;
        };
        androidSdk = androidComposition.androidsdk;

        # Headless emulator for testing the APK without a phone.
        androidEmulator = pkgs.androidenv.emulateApp {
          name = "dspctl-emulator";
          platformVersion = "35";
          abiVersion = "x86_64";
          systemImageType = "google_apis";
          app = null;
          enableGPU = false;
        };

        # Runs the vendor ALLControl (from the user's own MSI) under Wine, for
        # differential testing against dspctl-sim. Never shipped.
        allcontrol-wine = pkgs.writeShellApplication {
          name = "allcontrol-wine";
          runtimeInputs = with pkgs; [ wineWow64Packages.stable coreutils ];
          text = builtins.readFile ./scripts/allcontrol-wine.sh;
        };

        # Extracts + decompiles the vendor app from the user's MSI into
        # ./vendor-re (gitignored). Used only for protocol research.
        vendor-extract = pkgs.writeShellApplication {
          name = "vendor-extract";
          runtimeInputs = with pkgs; [
            (msitools.overrideAttrs (_: { doCheck = false; }))
            unzip
            python311
            coreutils
            findutils
          ];
          text = builtins.readFile ./scripts/vendor-extract.sh;
        };

        # Installs the latest build on a USB-connected iPhone. isideload-install
        # comes from the user's PATH (dotfiles).
        install-ios = pkgs.writeShellApplication {
          name = "install-ios";
          runtimeInputs = with pkgs; [ gh coreutils ];
          text = builtins.readFile ./packaging/ios/install.sh;
        };
      in
      {
        packages = {
          default = dspctl;
          inherit dspctl dspctl-cli dspctl-sim dspctl-app allcontrol-wine vendor-extract install-ios;
        } // lib.optionalAttrs (system == "x86_64-linux") {
          android-emulator = androidEmulator;
        };

        apps = {
          default = flake-utils.lib.mkApp { drv = dspctl-app; exePath = "/bin/dspctl-app"; };
          cli = flake-utils.lib.mkApp { drv = dspctl-cli; exePath = "/bin/dspctl"; };
          sim = flake-utils.lib.mkApp { drv = dspctl-sim; exePath = "/bin/dspctl-sim"; };
          allcontrol-wine = flake-utils.lib.mkApp { drv = allcontrol-wine; };
          vendor-extract = flake-utils.lib.mkApp { drv = vendor-extract; };
          install-ios = flake-utils.lib.mkApp { drv = install-ios; };
        };

        checks = {
          inherit dspctl-cli dspctl-sim;
          app = dspctl-app-unwrapped;
          tests = craneLib.cargoTest (commonArgs // { inherit cargoArtifacts; });
          clippy = craneLib.cargoClippy (commonArgs // {
            inherit cargoArtifacts;
            cargoClippyExtraArgs = "--all-targets -- --deny warnings";
          });
          fmt = craneLib.cargoFmt { inherit src; pname = "dspctl"; version = "0.1.0"; };
        };

        devShells.default = craneLib.devShell {
          checks = self.checks.${system};
          packages = with pkgs; [
            rust-analyzer
            slint-lsp
            cargo-nextest
            wireshark-cli
            python311
            wineWow64Packages.stable
            xvfb-run
            xdotool
            imagemagick
            allcontrol-wine
            vendor-extract
            install-ios
          ];
          LD_LIBRARY_PATH = lib.makeLibraryPath guiRuntimeLibs;
          shellHook = ''
            cat <<'BANNER'
            dspctl dev shell: FOSS control for ALLDSP amplifiers (Sinbosen D4-3500)

            Build / test       cargo build --workspace     cargo test --workspace     nix flake check
            Simulator          cargo run -p dspctl-sim -- --bind 127.0.0.1:50675 -v
            GUI                cargo run -p dspctl-app      (DSPCTL_CONNECT=127.0.0.1:50675 to auto-connect)
            CLI                cargo run -p dspctl -- -u 127.0.0.1 info
            CLI guide          cargo run -q -p dspctl -- guide        (setup files: guide setup)
            Android APK        nix develop .#android -c scripts/build-apk.sh
            iPhone install     install-ios [ipa]            (phone on USB, unlocked; signs with your Apple ID)
                               Installs the newest CI build of pushed main, offers to build first if it is outdated.
                               Rerun within 7 days to renew the signature. Details: packaging/ios/README.md
            Vendor diff test   unshare -rn bash scripts/allcontrol-vs-sim.sh <allcontrol-dir> target/debug/dspctl-sim <out>

            Docs: README.md  docs/cli-guide.md  docs/setup-files.md  docs/protocol.md  docs/device-model.md
            Safety: never point experiments at a live PA without --read-only first; the output limiter is capped at +12.6 dB.
            BANNER
          '';
        };

        devShells.android = pkgs.mkShell {
          packages = [
            rustToolchainAndroid
            androidSdk
            pkgs.jdk17
            pkgs.cargo-ndk
            pkgs.cargo-apk
            pkgs.gradle
            pkgs.pkg-config
          ];
          ANDROID_HOME = "${androidSdk}/libexec/android-sdk";
          ANDROID_SDK_ROOT = "${androidSdk}/libexec/android-sdk";
          ANDROID_NDK_ROOT = "${androidSdk}/libexec/android-sdk/ndk/30.0.16248370";
          JAVA_HOME = pkgs.jdk17.home;
          # Slint's Android backend compiles a Java helper against this jar.
          ANDROID_JAR = "${androidSdk}/libexec/android-sdk/platforms/android-35/android.jar";
          GRADLE_OPTS = "-Dorg.gradle.project.android.aapt2FromMavenOverride=${androidSdk}/libexec/android-sdk/build-tools/35.0.0/aapt2";
          shellHook = ''
            echo "dspctl Android shell: scripts/build-apk.sh -> target/release/apk/dspctl.apk (arm64 + x86_64)"
            echo "Install on a phone: adb install -r target/release/apk/dspctl.apk"
          '';
        };
      });
}
