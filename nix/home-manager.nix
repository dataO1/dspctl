# Home Manager module for dspctl.
#
#   inputs.dspctl.url = "github:dataO1/dspctl";
#   imports = [ inputs.dspctl.homeManagerModules.default ];
#   programs.dspctl = {
#     enable = true;
#     unit = "192.168.1.50";
#     presetDir = "~/Projects/dnb-pa-tuning/presets";   # optional
#   };
self:
{ config, lib, pkgs, ... }:
let
  cfg = config.programs.dspctl;
  # With presetDir the GUI is wrapped so DSPCTL_PRESET_DIR reaches it however
  # it is started (terminal, desktop entry, launcher), not only from login
  # shells that read home.sessionVariables.
  package =
    if cfg.presetDir == null then
      cfg.package
    else
      pkgs.symlinkJoin {
        name = "${cfg.package.name}-preset-dir";
        paths = [ cfg.package ];
        nativeBuildInputs = [ pkgs.makeWrapper ];
        postBuild = ''
          wrapProgram $out/bin/dspctl-app \
            --set DSPCTL_PRESET_DIR ${lib.escapeShellArg cfg.presetDir}
        '';
        inherit (cfg.package) meta;
      };
in
{
  options.programs.dspctl = {
    enable = lib.mkEnableOption "dspctl, network control for ALLDSP amplifiers (GUI, CLI, simulator)";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.dspctl;
      defaultText = lib.literalExpression "inputs.dspctl.packages.\${system}.dspctl";
      description = "The dspctl package (GUI `dspctl-app`, CLI `dspctl`, simulator `dspctl-sim`).";
    };

    unit = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "192.168.1.50";
      description = "Default amplifier address, exported as DSPCTL_UNIT so `dspctl` works without `-u`.";
    };

    presetDir = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "~/Projects/dnb-pa-tuning/presets";
      description = ''
        Folder of the GUI's preset files (setup TOML, one file per unit slot).
        Sets DSPCTL_PRESET_DIR for `dspctl-app` (the program is wrapped, so it
        also applies when started from a launcher or desktop entry). It
        overrides the folder chosen in the app's Settings, which then shows it
        read-only. A leading `~/` is expanded by the app. A string, not a Nix
        path, so the folder stays writable and is not copied into the store.
        `null`: the Settings value, else the platform default
        (`$XDG_DATA_HOME/dspctl/presets`).
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    home.packages = [ package ];
    home.sessionVariables = lib.mkIf (cfg.unit != null) { DSPCTL_UNIT = cfg.unit; };
  };
}
