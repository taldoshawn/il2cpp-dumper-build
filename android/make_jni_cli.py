#!/usr/bin/env python3
from pathlib import Path

src = Path("src/main.rs").read_text()
out = src.replace("il2cpp_dumper::", "crate::")
old_run = """fn run() -> Result<()> {
    let start_time = Instant::now();
    let cli = Cli::parse();"""
new_run = """fn run_inner(cli: Cli) -> Result<()> {
    let start_time = Instant::now();"""
assert old_run in out, "run header not found"
out = out.replace(old_run, new_run, 1)
marker = "\nfn main() {"
idx = out.rfind(marker)
assert idx != -1, "main not found"
out = out[:idx] + """
pub fn run_cli_args(args: Vec<String>) -> Result<()> {
    let cli = Cli::try_parse_from(args).map_err(|e| crate::error::Error::Other(e.to_string()))?;
    run_inner(cli)
}
"""
Path("src/jni_cli.rs").write_text(out)
print("generated src/jni_cli.rs", len(out))
