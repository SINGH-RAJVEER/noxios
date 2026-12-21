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
			declaration: dir.join("config/applications.nix"),
			state: dir.join("state"),
			profile: dir.join("profiles/noxios-applications"),
			home: dir.into(),
		},
	}
}

fn plan(applications: &Applications, base: Option<&[u8]>) -> Plan {
	Plan {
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
fn an_interrupted_change_never_overwrites_a_later_edit() {
	let dir = tempfile::tempdir().unwrap();
	let applications = scope(dir.path());
	applications
		.save(Path::new("/nix/store/new"), None, "after")
		.unwrap();
	fs::write(&applications.paths.declaration, "edited since").unwrap();
	let error = applications.recover().unwrap_err();
	assert!(error.to_string().contains("was edited since"), "{error:#}");
	assert_eq!(
		fs::read_to_string(&applications.paths.declaration).unwrap(),
		"edited since"
	);

	fs::write(&applications.paths.declaration, "after").unwrap();
	assert!(applications.recover().unwrap().is_some());
	assert!(!applications.paths.declaration.exists());
	assert!(applications.recover().unwrap().is_none());
}
