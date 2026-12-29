# Runs the usage count receiver behind Caddy, which keeps no access log.
{ config, lib, pkgs, ... }:
let
	cfg = config.services.noxi-telemetry-server;
in
{
	options.services.noxi-telemetry-server = {
		enable = lib.mkEnableOption "the receiver of noxi usage counts";
		package = lib.mkOption {
			type = lib.types.package;
			default = (import ./telemetry-server.nix { inherit pkgs; }).package;
			defaultText = lib.literalExpression "noxi-telemetry-server";
			description = "The receiver to run.";
		};
		domain = lib.mkOption {
			type = lib.types.str;
			description = "Name that Caddy serves with TLS. Builds name it as their recipient.";
		};
		port = lib.mkOption {
			type = lib.types.port;
			default = 4318;
			description = "Loopback port of the receiver.";
		};
	};

	config = lib.mkIf cfg.enable {
		systemd.services.noxi-telemetry-server = {
			description = "noxi usage count receiver";
			wantedBy = [ "multi-user.target" ];
			after = [ "network.target" ];
			environment = {
				NOXI_TELEMETRY_DB = "/var/lib/noxi-telemetry/counts.sqlite";
				NOXI_TELEMETRY_PORT = toString cfg.port;
			};
			serviceConfig = {
				ExecStart = lib.getExe cfg.package;
				Restart = "on-failure";
				DynamicUser = true;
				StateDirectory = "noxi-telemetry";
				StateDirectoryMode = "0700";
				UMask = "0077";
				CapabilityBoundingSet = "";
				NoNewPrivileges = true;
				ProtectSystem = "strict";
				ProtectHome = true;
				PrivateTmp = true;
				PrivateDevices = true;
				ProtectKernelTunables = true;
				ProtectKernelModules = true;
				ProtectControlGroups = true;
				ProtectClock = true;
				ProtectHostname = true;
				ProtectKernelLogs = true;
				RestrictAddressFamilies = [ "AF_INET" "AF_INET6" "AF_UNIX" ];
				RestrictNamespaces = true;
				RestrictRealtime = true;
				LockPersonality = true;
				SystemCallArchitectures = "native";
				# It only ever talks to the proxy on this machine.
				IPAddressDeny = "any";
				IPAddressAllow = "localhost";
			};
		};

		services.caddy = {
			enable = true;
			virtualHosts.${cfg.domain} = {
				logFormat = "output discard";
				# Caddy logs an answer of 500 or more with the address of the client,
				# whatever the access log is, unless an error route handles it.
				extraConfig = ''
					reverse_proxy 127.0.0.1:${toString cfg.port} {
						header_up X-Forwarded-For {remote_host}
					}
					handle_errors {
						respond "" {err.status_code}
					}
				'';
			};
		};
		networking.firewall.allowedTCPPorts = [ 80 443 ];
	};
}
