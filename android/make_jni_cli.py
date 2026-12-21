#!/usr/bin/env python3
from pathlib import Path

# Workflow unpacks the upstream crate into <repo>/src, so the crate root is
# src/src/ (repo-relative) and Cargo.toml lives at src/Cargo.toml.
src_path = Path("src/src/main.rs")
if not src_path.exists():
    raise SystemExit(f"missing {src_path}; cwd={Path.cwd()} contents={sorted(p.name for p in Path('.').iterdir())}")

src = src_path.read_text()
out = src.replace("il2cpp_dumper::", "crate::")
old_run = """fn run() -> Result<()> {
    let start_time = Instant::now();
    let cli = Cli::parse();"""
new_run = """fn run_inner(cli: Cli) -> Result<()> {
    let start_time = Instant::now();"""
if old_run not in out:
    raise SystemExit("run header not found in main.rs")
out = out.replace(old_run, new_run, 1)
marker = "\nfn main() {"
idx = out.rfind(marker)
if idx == -1:
    raise SystemExit("fn main() not found in main.rs")
out = out[:idx] + """
pub fn run_cli_args(args: Vec<String>) -> Result<()> {
    let cli = Cli::try_parse_from(args).map_err(|e| crate::error::Error::Other(e.to_string()))?;
    run_inner(cli)
}
"""
dst = Path("src/src/jni_cli.rs")
dst.write_text(out)
print("generated", dst, len(out))
