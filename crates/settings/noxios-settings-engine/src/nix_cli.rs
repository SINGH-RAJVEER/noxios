//! Running the packaged `nix` for package questions: bounded output, a killed
//! child when the caller goes away, and the error text a user can act on.

use std::process::Stdio;

use anyhow::{Context, Result};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use crate::build::engine_program;

/// Enough for a JSON answer about a handful of packages.
pub const MAX_OUTPUT_BYTES: usize = 50 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 256 * 1024;

/// What one `nix` run printed.
#[derive(Debug, Clone)]
pub struct NixOutput {
	pub success: bool,
	pub stdout: Vec<u8>,
	pub stderr: String,
}

/// Runs `nix <args>` to the end. A failed run is an `Ok` with `success` false,
/// because several callers read the reason from `stderr`.
pub async fn run(args: &[String], max_bytes: usize) -> Result<NixOutput> {
	run_program("nix", args, max_bytes).await
}

/// Runs one of the engine's programs to the end.
pub async fn run_program(program: &str, args: &[String], max_bytes: usize) -> Result<NixOutput> {
	run_command(
		program,
		Command::new(engine_program(program)),
		args,
		max_bytes,
	)
	.await
}

/// Runs one of the engine's programs as root. sudo asks for a password on the
/// controlling terminal.
pub async fn run_as_root(program: &str, args: &[String], max_bytes: usize) -> Result<NixOutput> {
	let mut command = Command::new(crate::build::sudo_program());
	command.arg(engine_program(program));
	run_command("sudo", command, args, max_bytes).await
}

async fn run_command(
	program: &str,
	mut command: Command,
	args: &[String],
	max_bytes: usize,
) -> Result<NixOutput> {
	let mut child = command
		.args(args)
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.kill_on_drop(true)
		.spawn()
		.with_context(|| format!("invoking `{program}` (is nix installed and on PATH?)"))?;
	let stdout = child.stdout.take().context("capturing nix output")?;
	let stderr = child.stderr.take().context("capturing nix errors")?;
	let errors = tokio::spawn(read_truncated(stderr, MAX_ERROR_BYTES));
	let stdout = match read_limited(stdout, max_bytes).await {
		Ok(stdout) => stdout,
		Err(error) => {
			let _ = child.kill().await;
			let _ = child.wait().await;
			let _ = errors.await;
			return Err(error);
		}
	};
	let status = child.wait().await.context("waiting for nix")?;
	let stderr = errors.await.context("joining the nix error reader")??;
	Ok(NixOutput {
		success: status.success(),
		stdout,
		stderr: String::from_utf8_lossy(&stderr).trim().to_owned(),
	})
}

/// The flags every flake-aware call passes, so an unconfigured nix works too.
#[must_use]
pub fn flake_args(command: &[&str]) -> Vec<String> {
	["--extra-experimental-features", "nix-command flakes"]
		.iter()
		.chain(command)
		.map(|arg| (*arg).to_owned())
		.collect()
}

/// Evaluates `expr` to JSON.
pub async fn eval_json(expr: &str) -> Result<serde_json::Value> {
	let output = eval_output(expr).await?;
	anyhow::ensure!(output.success, "{}", error_line(&output.stderr));
	serde_json::from_slice(&output.stdout).context("reading the evaluation result")
}

/// Evaluates `expr` to JSON with access to unlocked paths, which reading the
/// user's own configuration needs.
pub async fn eval_impure_json(expr: &str) -> Result<serde_json::Value> {
	let mut args = flake_args(&["eval", "--impure", "--json", "--expr"]);
	args.push(expr.to_owned());
	let output = run(&args, MAX_OUTPUT_BYTES).await?;
	anyhow::ensure!(output.success, "{}", error_line(&output.stderr));
	serde_json::from_slice(&output.stdout).context("reading the evaluation result")
}

/// Evaluates `expr` to JSON and hands back the raw result, for callers that
/// read the evaluation error.
pub async fn eval_output(expr: &str) -> Result<NixOutput> {
	let mut args = flake_args(&["eval", "--json", "--expr"]);
	args.push(expr.to_owned());
	run(&args, MAX_OUTPUT_BYTES).await
}

/// The last `error:` message of a nix run, without the evaluation trace that
/// leads to it.
#[must_use]
pub fn error_line(stderr: &str) -> String {
	let lines: Vec<&str> = stderr.lines().collect();
	let start = lines
		.iter()
		.rposition(|line| line.trim_start().starts_with("error:"));
	let Some(start) = start else {
		return stderr.trim().to_owned();
	};
	let first = lines[start]
		.trim_start()
		.trim_start_matches("error:")
		.trim();
	let mut text = vec![first.to_owned()];
	text.extend(
		lines[start + 1..]
			.iter()
			.map(|line| line.trim().to_owned())
			.take_while(|line| !line.is_empty()),
	);
	text.retain(|line| !line.is_empty());
	text.join("\n")
}

/// A Nix string literal.
#[must_use]
pub fn nix_string(text: &str) -> String {
	let escaped = text
		.replace('\\', "\\\\")
		.replace('"', "\\\"")
		.replace("${", "\\${");
	format!("\"{escaped}\"")
}

/// A Nix list of string literals.
#[must_use]
pub fn nix_strings<S: AsRef<str>>(items: impl IntoIterator<Item = S>) -> String {
	let items: Vec<String> = items
		.into_iter()
		.map(|item| nix_string(item.as_ref()))
		.collect();
	format!("[ {} ]", items.join(" "))
}

/// Splits an attribute path such as `python3Packages.rich` or
/// `nodePackages."my.tool"` into its names.
#[must_use]
pub fn split_attr(attr: &str) -> Vec<String> {
	let mut names = Vec::new();
	let mut current = String::new();
	let mut quoted = false;
	for ch in attr.chars() {
		match ch {
			'"' => quoted = !quoted,
			'.' if !quoted => names.push(std::mem::take(&mut current)),
			_ => current.push(ch),
		}
	}
	names.push(current);
	names
}

/// The attribute path as Nix code: each name quoted when it is not a plain
/// identifier, as in `haskellPackages."3d-view"`.
#[must_use]
pub fn attr_code(attr: &str) -> String {
	let names: Vec<String> = split_attr(attr)
		.iter()
		.map(|name| crate::wiring::attr_name(name))
		.collect();
	names.join(".")
}

/// The attribute path that `code` spells, as [`split_attr`] takes it and
/// `search` prints it: quoted only where a name has a dot. `None` when it is
/// not an attribute path of plain names and simple strings.
#[must_use]
pub fn attr_from_code(code: &str) -> Option<String> {
	let quotes = code.matches('"').count();
	if !quotes.is_multiple_of(2) || code.contains(['$', '\\', '(', '[', '{', ' ']) {
		return None;
	}
	let mut rest = code;
	let mut names = Vec::new();
	loop {
		let (name, after) = match rest.strip_prefix('"') {
			Some(quoted) => quoted.split_once('"')?,
			None => {
				let end = rest.find('.').unwrap_or(rest.len());
				let (name, after) = rest.split_at(end);
				crate::scan::is_nix_ident(name).then_some(())?;
				(name, after)
			}
		};
		(!name.is_empty()).then_some(())?;
		names.push(if name.contains('.') {
			format!("\"{name}\"")
		} else {
			name.to_owned()
		});
		if after.is_empty() {
			return Some(names.join("."));
		}
		rest = after.strip_prefix('.')?;
	}
}

pub(crate) async fn read_limited<R>(mut reader: R, max_bytes: usize) -> Result<Vec<u8>>
where
	R: AsyncRead + Unpin,
{
	let mut out = Vec::new();
	let mut buf = [0; 8192];
	loop {
		let n = reader.read(&mut buf).await.context("reading nix output")?;
		if n == 0 {
			break;
		}
		if out.len() + n > max_bytes {
			anyhow::bail!("nix output exceeded {} MiB", max_bytes / 1024 / 1024);
		}
		out.extend_from_slice(&buf[..n]);
	}
	Ok(out)
}

/// Keeps the end of a long error stream, where nix puts the message.
async fn read_truncated<R>(mut reader: R, max_bytes: usize) -> Result<Vec<u8>>
where
	R: AsyncRead + Unpin,
{
	let mut out = Vec::new();
	let mut buf = [0; 8192];
	loop {
		let n = reader.read(&mut buf).await.context("reading nix errors")?;
		if n == 0 {
			break;
		}
		out.extend_from_slice(&buf[..n]);
		if out.len() > max_bytes * 2 {
			out.drain(..out.len() - max_bytes);
		}
	}
	if out.len() > max_bytes {
		out.drain(..out.len() - max_bytes);
	}
	Ok(out)
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::io::Cursor;

	#[tokio::test]
	async fn output_over_the_limit_is_an_error_and_the_limit_itself_is_not() {
		let bytes = b"abcdef".to_vec();
		assert_eq!(
			read_limited(Cursor::new(bytes.clone()), 6).await.unwrap(),
			b"abcdef"
		);
		let error = read_limited(Cursor::new(bytes), 5).await.unwrap_err();
		assert!(error.to_string().contains("exceeded"));
	}

	#[tokio::test]
	async fn long_errors_keep_their_end() {
		let out = read_truncated(Cursor::new(b"abcdef".to_vec()), 3)
			.await
			.unwrap();
		assert_eq!(out, b"def");
	}

	#[test]
	fn error_line_drops_the_trace() {
		let stderr = "error:\n       … while evaluating\n         at x:1\n\n       error: 'abbreviate' has been removed\n       since 2024";
		assert_eq!(
			error_line(stderr),
			"'abbreviate' has been removed\nsince 2024"
		);
		assert_eq!(error_line("plain"), "plain");
	}

	#[test]
	fn literals_escape_antiquotation() {
		assert_eq!(nix_string(r#"a"${b}\"#), r#""a\"\${b}\\""#);
		assert_eq!(nix_strings(["a", "b"]), r#"[ "a" "b" ]"#);
	}

	#[test]
	fn quoted_attribute_names_keep_their_dots() {
		assert_eq!(
			split_attr("python3Packages.rich"),
			["python3Packages", "rich"]
		);
		assert_eq!(split_attr(r#"a."b.c".d"#), ["a", "b.c", "d"]);
	}

	#[test]
	fn an_attribute_path_is_quoted_only_where_nix_needs_it() {
		for (attr, code) in [
			("python3Packages.rich", "python3Packages.rich"),
			("haskellPackages.3d-view", r#"haskellPackages."3d-view""#),
			("7zz", r#""7zz""#),
			("a.with.b'", r#"a."with".b'"#),
			(r#"a."b.c".d"#, r#"a."b.c".d"#),
		] {
			assert_eq!(attr_code(attr), code);
			assert_eq!(attr_from_code(code).as_deref(), Some(attr));
		}
		for code in [r#"a."${b}""#, "a..b", "3d", r#"a."b"#, r#"a."b"c"#, ""] {
			assert_eq!(attr_from_code(code), None, "{code}");
		}
	}
}
