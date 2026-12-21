mod app;
mod askpass;
mod delta;
mod keyboard;
mod migration;
mod model;
mod native;
mod nixos;
mod options;
mod rendering;
mod reports;
mod repository;
mod theme;
mod ui;

fn main() -> std::process::ExitCode {
	native::main()
}
