# Urd's privileged helper on NixOS: a module to import from configuration.nix.
#
#   imports = [ ./urd-privhelper.nix ];
#   services.urd-privhelper = {
#     enable = true;
#     package = <a package with bin/urd-privhelper>;
#     users = [ "alice" ];
#   };
#
# The units are those of contrib/privhelper/systemd; see that folder's README for what the
# helper does, and why the service has no mount namespace of its own.
{ config, lib, ... }:

let
  cfg = config.services.urd-privhelper;
in
{
  options.services.urd-privhelper = {
    enable = lib.mkEnableOption "Urd's privileged helper, which mounts for the members of the group urd";

    package = lib.mkOption {
      type = lib.types.package;
      description = "The package whose bin/urd-privhelper is the helper.";
    };

    users = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      description = "The users who may ask the helper for mounts (made members of the group urd).";
    };
  };

  config = lib.mkIf cfg.enable {
    users.groups.urd.members = cfg.users;

    systemd.sockets.urd-privhelper = {
      description = "Urd's privileged helper (socket)";
      wantedBy = [ "sockets.target" ];
      socketConfig = {
        ListenStream = "/run/urd-privhelper.sock";
        SocketUser = "root";
        SocketGroup = "urd";
        SocketMode = "0660";
        RemoveOnStop = true;
        Accept = false;
      };
    };

    systemd.services.urd-privhelper = {
      description = "Urd's privileged helper";
      requires = [ "urd-privhelper.socket" ];
      after = [ "urd-privhelper.socket" ];
      serviceConfig = {
        Type = "simple";
        ExecStart = "${cfg.package}/bin/urd-privhelper";
        User = "root";
        RuntimeDirectory = "urd-privhelper";
        RuntimeDirectoryMode = "0700";
        RuntimeDirectoryPreserve = true;
        UMask = "0077";
        # No option that gives the service a mount namespace of its own (ProtectSystem,
        # ProtectHome, PrivateTmp, PrivateDevices, ...): its mounts must be the system's.
        CapabilityBoundingSet = [ "CAP_SYS_ADMIN" "CAP_DAC_READ_SEARCH" ];
        AmbientCapabilities = "";
        NoNewPrivileges = true;
        DevicePolicy = "closed";
        DeviceAllow = [ "/dev/fuse rw" ];
        RestrictAddressFamilies = [ "AF_UNIX" ];
        RestrictNamespaces = true;
        RestrictRealtime = true;
        # Not RestrictSUIDSGID: it makes openat2 fail, which the helper opens every path with.
        LockPersonality = true;
        MemoryDenyWriteExecute = true;
        SystemCallArchitectures = "native";
        SystemCallFilter = [ "@system-service" "@mount" ];
        SystemCallErrorNumber = "EPERM";
        KeyringMode = "private";
        TimeoutStopSec = 10;
      };
    };
  };
}
