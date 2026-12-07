# The guest: a kernel, a container engine and (later) the harness. The system is a read-only
# disk that is replaced whole; everything that must outlive it lives on the data disk.
{ harness, lib, modulesPath, pkgs, ... }:
let
  # Runs the harness for one connection from the Mac, with the Mac's harness folder as its own.
  serve = what: pkgs.writeShellScript "agent-wm-${what}" ''
    export AGENT_HARNESS_HOME="$(cat /run/agent-wm/home)" AGENT_HARNESS_IN_VM=1 HOME=/root
    exec ${harness}/bin/agent-harness guest ${what}
  '';
  connection = what: {
    serviceConfig = { ExecStart = serve what; StandardInput = "socket"; StandardOutput = "socket"; StandardError = "journal"; };
    path = [ pkgs.docker pkgs.systemd pkgs.util-linux ];
  };
  listen = port: {
    wantedBy = [ "sockets.target" ];
    requires = [ "agent-wm-home.service" ];
    after = [ "agent-wm-home.service" ];
    # Any connection from the Mac: the virtual machine's socket device, not the network.
    socketConfig = { ListenStream = "vsock::${toString port}"; Accept = true; };
  };
in {
  imports = [ (modulesPath + "/profiles/minimal.nix") ];

  boot.loader.grub.enable = false;
  boot.kernelParams = [ "console=hvc0" ];
  boot.initrd.availableKernelModules = [ "virtio_pci" "virtio_blk" "squashfs" ];

  # Disks by the order the Mac side attaches them: the system, then the data.
  fileSystems."/" = { fsType = "tmpfs"; options = [ "mode=0755" "size=25%" ]; };
  fileSystems."/nix/store" = { device = "/dev/vda"; fsType = "squashfs"; options = [ "ro" ]; neededForBoot = true; };
  fileSystems."/data" = { device = "/dev/vdb"; fsType = "ext4"; autoFormat = true; };

  networking.hostName = "agent-wm";
  networking.useDHCP = lib.mkDefault true;
  networking.firewall.enable = false;

  virtualisation.docker.enable = true;
  virtualisation.docker.daemon.settings.data-root = "/data/docker";
  systemd.services.docker.unitConfig.RequiresMountsFor = [ "/data" ];

  # The Mac's harness folder, mounted where the Mac has it (`agentwm.home=` on the kernel's
  # command line), so a path means the same on both sides.
  systemd.services.agent-wm-home = {
    # The sockets below wait for it and are themselves part of early start-up, so it cannot
    # wait for the whole of that as services do by default: the two would wait for each other.
    unitConfig.DefaultDependencies = false;
    after = [ "local-fs.target" "systemd-modules-load.service" ];
    before = [ "shutdown.target" ];
    conflicts = [ "shutdown.target" ];
    serviceConfig = { Type = "oneshot"; RemainAfterExit = true; };
    path = [ pkgs.util-linux pkgs.coreutils pkgs.gnused ];
    script = ''
      home="$(sed -n 's/.*agentwm\.home=\([^ ]*\).*/\1/p' /proc/cmdline)"
      [ -n "$home" ] || { echo "no agentwm.home= on the kernel command line"; exit 1; }
      mkdir -p "$home" /run/agent-wm
      mountpoint -q "$home" || mount -t virtiofs home "$home"
      # Every other folder the Mac shares appears under here, and is then put at its own path.
      mkdir -p /run/agent-wm/mac
      mountpoint -q /run/agent-wm/mac || mount -t virtiofs mac /run/agent-wm/mac
      echo "$home" > /run/agent-wm/home
    '';
  };
  # The two ways in from the Mac (see crates/harness-core/src/guest.rs): harness commands, and
  # links to a desktop's port.
  systemd.sockets.agent-wm-control = listen 7000;
  systemd.services."agent-wm-control@" = connection "control";
  systemd.sockets.agent-wm-link = listen 7001;
  systemd.services."agent-wm-link@" = connection "link";

  # The system's log goes to its console, which the Mac keeps as vm/console.log.
  services.journald.settings.Journal = { ForwardToConsole = "yes"; TTYPath = "/dev/hvc0"; MaxLevelConsole = "info"; };

  services.getty.autologinUser = "root";
  # Nobody logs in: the only ways in are the console and the sockets the Mac side opens.
  users.mutableUsers = false;
  users.allowNoPasswordLogin = true;
  system.stateVersion = "26.11";
}
