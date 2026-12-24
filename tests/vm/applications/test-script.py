# Driven by tests/vm/applications/test.nix, which puts REBUILT, the system the
# rebuild switches to, in front of this.

import json
import shlex

PROFILE = "/nix/var/nix/profiles/noxios-applications"
APPS = "noxios-settings apps"


def run_as(user: str, command: str) -> str:
	return machine.succeed(f"su -l {user} -c {shlex.quote(command)}").strip()


def system() -> tuple[str, str]:
	return (
		machine.succeed("readlink -f /run/current-system").strip(),
		machine.succeed("readlink -f /nix/var/nix/profiles/system").strip(),
	)


def applications(user: str, options: str = "") -> dict:
	return json.loads(run_as(user, f"{APPS} {options} list --json"))


def finder_runs() -> None:
	# For somebody who did not install it.
	assert run_as("tester", "command -v finder") == f"{PROFILE}/bin/finder"
	assert run_as("tester", "finder") == "finder 1.0"
	assert run_as("tester", "~/.local/state/nix/profiles/noxios-applications/bin/viewer") == "viewer 1.0"
	status = applications("tester", "--machine")
	assert status["inSync"], status
	assert list(status["applications"]) == ["finder"], status


machine.start()
machine.wait_for_unit("multi-user.target")

with subtest("adding applications switches no system"):
	first = system()
	run_as("admin", f"{APPS} --machine add finder --yes")
	run_as("tester", f"{APPS} add viewer --yes")
	assert system() == first
	generation = machine.succeed(f"readlink -f {PROFILE}").strip()
	finder_runs()
	# Only an administrator can change the shared ones.
	machine.fail(f"su -l tester -c {shlex.quote(f'{APPS} --machine add viewer --yes')}")
	assert machine.succeed(f"readlink -f {PROFILE}").strip() == generation

with subtest("they stay through an ordinary rebuild"):
	machine.succeed(f"nixos-rebuild switch --no-reexec --store-path {REBUILT}")
	assert system() == (REBUILT, REBUILT), system()
	assert machine.succeed("cat /etc/hostname").strip() == "rebuilt"
	assert machine.succeed(f"readlink -f {PROFILE}").strip() == generation
	finder_runs()

with subtest("they stay through a garbage collection and a reboot"):
	machine.succeed("nix-store --gc")
	machine.shutdown()
	machine.start()
	machine.wait_for_unit("multi-user.target")
	booted = machine.succeed("readlink -f /run/booted-system").strip()
	assert booted == REBUILT, booted
	assert machine.succeed(f"readlink -f {PROFILE}").strip() == generation
	finder_runs()

with subtest("they can be changed afterwards, again without the system"):
	# The rebuild moved the channel. The applications keep theirs until they
	# are updated.
	run_as("admin", f"{APPS} --machine add viewer --yes")
	assert run_as("tester", f"{PROFILE}/bin/viewer") == "viewer 1.0"
	run_as("admin", f"{APPS} --machine update --yes")
	assert run_as("tester", f"{PROFILE}/bin/finder") == "finder 2.0"
	run_as("admin", f"{APPS} --machine rollback 1 --yes")
	assert machine.succeed(f"readlink -f {PROFILE}").strip() == generation
	finder_runs()
	assert system() == (REBUILT, REBUILT), system()
