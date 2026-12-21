# Home Manager module for dspctl.
#
#   inputs.dspctl.url = "github:dataO1/dspctl";
#   imports = [ inputs.dspctl.homeManagerModules.default ];
#   programs.dspctl = { enable = true; unit = "192.168.1.50"; };
self:
{ config, lib, pkgs, ... }:
let
  cfg = config.programs.dspctl;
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
  };

  config = lib.mkIf cfg.enable {
    home.packages = [ cfg.package ];
    home.sessionVariables = lib.mkIf (cfg.unit != null) { DSPCTL_UNIT = cfg.unit; };
  };
}
