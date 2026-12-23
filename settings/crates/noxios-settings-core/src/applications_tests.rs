use super::*;

const SYSTEM: &str = "x86_64-linux";

fn source(hash: &str) -> PackageSource {
	PackageSource::from_path_for_test(Path::new("/fixture/nixpkgs"), hash, SYSTEM)
}

fn application(name: &str) -> Application {
	Application {
		name: name.into(),
		version: Some("1.0".into()),
		allow: BTreeSet::new(),
		source: None,
		held: false,
	}
}

fn declaration() -> Declaration {
	Declaration {
		source: source("sha256-one"),
		applications: BTreeMap::from([("finder".into(), application("finder-1.0"))]),
	}
}

fn scope(dir: &Path) -> Applications {
	Applications {
		paths: Paths {
			owner: Owner::User,
			declaration: dir.join("config/applications.nix"),
			state: dir.join("state"),
			profile: dir.join("profiles/noxios-applications"),
			home: dir.into(),
		},
	}
}

fn plan(applications: &Applications, base: Option<&[u8]>) -> Plan {
	Plan {
		owner: Owner::User,
		summary: Vec::new(),
		declaration: declaration(),
		base: base.map(Into::into),
		generation: None,
		profile: applications.paths.profile.clone(),
		source: source("sha256-one"),
		builds: Vec::new(),
		downloads: 0,
		duplicates: Vec::new(),
		notes: Vec::new(),
		changed: true,
		on_path: false,
	}
}

fn environment(dir: &Path) -> Environment {
	Environment::new(dir, dir, &dir.join("state"), "tester", "/bin".into())
}

#[test]
fn a_declaration_survives_its_file_and_names_every_source_once() {
	let mut declared = declaration();
	let mut other = application("viewer-2.0");
	other.source = Some(source("sha256-two"));
	other.held = true;
	other.allow = BTreeSet::from([Allow::Unfree]);
	declared
		.applications
		.insert("sets.viewer".into(), other.clone());
	declared.applications.insert("viewer".into(), other);
	let file = render(&declared).unwrap();
	assert_eq!(parse(&file).unwrap(), declared);
	assert_eq!(file.matches("builtins.fetchTree").count(), 2, "{file}");
	assert!(file.contains("pkgs1.\"sets\".\"viewer\""), "{file}");
	assert!(file.contains("[ \"viewer\" \"viewer\" ]"), "{file}");
	assert!(parse("{ }").is_err());
}

#[tokio::test]
async fn a_plan_is_refused_once_the_declaration_moved() {
	let dir = tempfile::tempdir().unwrap();
	let applications = scope(dir.path());
	let stale = plan(&applications, None);
	let theirs = render(&Declaration {
		applications: BTreeMap::new(),
		..declaration()
	})
	.unwrap();
	write_atomic(&applications.paths.declaration, theirs.as_bytes()).unwrap();
	let error = applications
		.apply(&stale, &environment(dir.path()))
		.await
		.unwrap_err();
	assert!(error.to_string().contains("plan it again"), "{error:#}");
	assert_eq!(
		fs::read_to_string(&applications.paths.declaration).unwrap(),
		theirs
	);

	// The same for a profile that something else switched.
	fs::create_dir_all(applications.paths.profile.parent().unwrap()).unwrap();
	std::os::unix::fs::symlink("elsewhere", &applications.paths.profile).unwrap();
	let error = applications
		.apply(
			&plan(&applications, Some(theirs.as_bytes())),
			&environment(dir.path()),
		)
		.await
		.unwrap_err();
	assert!(error.to_string().contains("profile changed"), "{error:#}");
}

#[test]
fn only_one_change_runs_at_a_time() {
	let dir = tempfile::tempdir().unwrap();
	let applications = scope(dir.path());
	let held = applications.lock().unwrap();
	let error = applications.status(&environment(dir.path())).unwrap_err();
	assert!(error.to_string().contains("another change"), "{error:#}");
	drop(held);
	applications.status(&environment(dir.path())).unwrap();
}

#[test]
fn an_unfinished_change_never_overwrites_a_later_edit() {
	let dir = tempfile::tempdir().unwrap();
	let applications = scope(dir.path());
	let declaration = &applications.paths.declaration;
	let read = |path: &Path| fs::read_to_string(path).unwrap();
	// A declaration kept in a dotfiles repository, readable by a group.
	let dotfiles = dir.path().join("dotfiles/applications.nix");
	fs::create_dir_all(declaration.parent().unwrap()).unwrap();
	std::os::unix::fs::symlink(&dotfiles, declaration).unwrap();
	write_atomic(declaration, b"before").unwrap();
	let mode = std::os::unix::fs::PermissionsExt::from_mode(0o640);
	fs::set_permissions(&dotfiles, mode).unwrap();
	let mode =
		|| std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&dotfiles).unwrap().permissions());

	// Whether the change failed or the process died makes no difference.
	for died in [true, false] {
		let undo = || {
			if died {
				applications.recover().unwrap().expect("a recovery")
			} else {
				applications.restore(Some(b"before"), "after").unwrap()
			}
		};
		let built = Path::new("/nix/store/new");
		applications.save(built, Some(b"before"), "after").unwrap();
		assert_eq!(read(&dotfiles), "after");
		undo();
		assert_eq!(read(&dotfiles), "before");
		assert_eq!(mode() & 0o777, 0o640);

		applications.save(built, Some(b"before"), "after").unwrap();
		fs::write(declaration, "edited since").unwrap();
		let said = undo();
		assert!(said.contains("keeps the edit"), "{said}");
		assert_eq!(read(&dotfiles), "edited since");
		let kept = applications.paths.state.join("applications-before.nix");
		assert!(said.contains(&kept.display().to_string()), "{said}");
		assert_eq!(read(&kept), "before");
		assert!(applications.recover().unwrap().is_none());
		fs::write(declaration, "before").unwrap();
	}
	assert!(declaration.is_symlink());

	// What a killed build left is removed by the next command.
	let left = applications.paths.state.join(format!("{STAGED}x.nix"));
	fs::write(&left, "").unwrap();
	drop(applications.lock().unwrap());
	assert!(!left.exists());
}
