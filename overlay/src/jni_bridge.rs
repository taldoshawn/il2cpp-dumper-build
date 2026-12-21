//! In-process JNI bridge for the Android DumpCS / Rodroid apps.
//! Exports the four DumperBridge native methods and runs the fixed
//! il2cpp-dumper-rs 8.5 pipeline in this process (no exec of app data).

use std::io::{Read, Write};
use std::panic;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use jni::errors::LogContextErrorAndDefault;
use jni::jni_str;
use jni::jni_sig;
use jni::objects::{Global, JClass, JObject, JString, JValue};
use jni::sys::jstring;
use jni::{Env, EnvUnowned};

const DEFAULT_CONFIG: &str = concat!(
    "{\"dumpMethod\":true,\"dumpField\":true,\"dumpProperty\":true,\"dumpAttribute\":true,",
    "\"dumpMethodOffset\":true,\"dumpFieldOffset\":true,\"dumpTypeDefIndex\":true,",
    "\"dumpAssemblyName\":true,\"generateStruct\":false,\"generateDummyDll\":false,",
    "\"splitDumpPerType\":false,\"generateGenericsDump\":false,",
    "\"generateCppScaffold\":false,\"generateUnityHeaders\":false,",
    "\"methodBodyMode\":\"off\",\"ilRecovery\":false,",
    "\"dumpStaticFieldMetadata\":false}"
);

fn method_context(name: &'static str) -> String {
    name.to_string()
}

fn read_file_head(path: &str, n: usize) -> Vec<u8> {
    std::fs::File::open(path)
        .map(|mut f| {
            let mut buf = vec![0u8; n];
            let got = f.read(&mut buf).unwrap_or(0);
            buf.truncate(got);
            buf
        })
        .unwrap_or_default()
}

fn read_magic_u32(data: &[u8]) -> u32 {
    if data.len() < 4 {
        return 0;
    }
    u32::from_le_bytes([data[0], data[1], data[2], data[3]])
}

fn detect_format_label(path: &str) -> String {
    let head = read_file_head(path, 8);
    if head.len() >= 4 {
        let m32 = read_magic_u32(&head);
        if m32 == 0xFAB11BAF {
            return "Metadata".into();
        }
        if m32 == 0x464C457F {
            return if head.len() >= 5 && head[4] == 2 { "ELF64" } else { "ELF32" }.into();
        }
        if m32 == 0xFEEDFACF {
            return "MachO64".into();
        }
        if m32 == 0xFEEDFACE {
            return "MachO32".into();
        }
        if m32 == 0xBEBAFECA {
            return "Fat Mach-O".into();
        }
        if m32 == 0x304F534E {
            return "NSO".into();
        }
        if m32 == 0x6D736100 {
            return "WASM".into();
        }
        if head.len() >= 2 && u16::from_le_bytes([head[0], head[1]]) == 0x5A4D {
            return "PE".into();
        }
    }
    "Unknown".into()
}

fn clean_output_line(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            i += 1;
            if i < bytes.len() && bytes[i] == b'[' {
                i += 1;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            } else if i < bytes.len() {
                i += 1;
            }
            continue;
        }
        if b == b'\r' || b == b'\t' {
            out.push(' ');
            i += 1;
        } else if (0x20..0x7f).contains(&b) {
            out.push(b as char);
            i += 1;
        } else if b >= 0x80 {
            out.push('?');
            i += 1;
            while i < bytes.len() && (bytes[i] & 0xc0) == 0x80 {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    out.trim().to_string()
}

fn call_callback_log(env: &mut Env<'_>, callback: &Global<JObject<'static>>, msg: &str) {
    let Ok(jmsg) = env.new_string(msg) else {
        return;
    };
    let jmsg: JObject = jmsg.into();
    let cb = callback.as_obj();
    let _ = env.call_method(
        cb,
        jni_str!("onLog"),
        jni_sig!("(Ljava/lang/String;)V"),
        &[JValue::Object(&jmsg)],
    );
}

fn run_cli_captured(args: Vec<String>) -> (std::result::Result<(), String>, Vec<String>) {
    #[cfg(unix)]
    {
        let mut fds = [0i32; 2];
        let pipe_ok = unsafe { libc::pipe(fds.as_mut_ptr()) } == 0;
        if !pipe_ok {
            let res = crate::jni_cli::run_cli_args(args).map_err(|e| e.to_string());
            return (res, Vec::new());
        }
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        let saved_out = unsafe { libc::dup(1) };
        let saved_err = unsafe { libc::dup(2) };
        unsafe {
            libc::dup2(fds[1], 1);
            libc::dup2(fds[1], 2);
            libc::close(fds[1]);
        }
        let reader_fd = fds[0];
        let reader = std::thread::spawn(move || {
            use std::os::fd::FromRawFd;
            let mut f = unsafe { std::fs::File::from_raw_fd(reader_fd) };
            let mut buf = Vec::new();
            let _ = f.read_to_end(&mut buf);
            buf
        });
        let result = crate::jni_cli::run_cli_args(args);
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        unsafe {
            if saved_out >= 0 {
                libc::dup2(saved_out, 1);
                libc::close(saved_out);
            }
            if saved_err >= 0 {
                libc::dup2(saved_err, 2);
                libc::close(saved_err);
            }
        }
        let buf = reader.join().unwrap_or_default();
        let text = String::from_utf8_lossy(&buf);
        let mut lines = Vec::new();
        for raw in text.split('\n') {
            let line = clean_output_line(raw);
            if !line.is_empty() {
                lines.push(line);
            }
        }
        (result.map_err(|e| e.to_string()), lines)
    }
    #[cfg(not(unix))]
    {
        let res = crate::jni_cli::run_cli_args(args).map_err(|e| e.to_string());
        (res, Vec::new())
    }
}

fn dump_dirs(base: &str) -> Vec<(u32, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(base) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        if let Some(name) = e.file_name().to_str() {
            if let Some(rest) = name.strip_prefix("Dump") {
                if let Ok(n) = rest.parse::<u32>() {
                    out.push((n, e.path()));
                }
            }
        }
    }
    out
}

fn newest_new_dump_dir(base: &str, before: &[u32]) -> Option<PathBuf> {
    let dirs = dump_dirs(base);
    let fresh = dirs
        .iter()
        .filter(|(n, _)| !before.contains(n))
        .max_by_key(|(n, _)| *n)
        .map(|(_, p)| p.clone());
    fresh.or_else(|| dirs.iter().max_by_key(|(n, _)| *n).map(|(_, p)| p.clone()))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_rodroid_il2cppdumper_utils_DumperBridge_detectFormat<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    path: JString<'local>,
) -> jstring {
    let label = unowned_env
        .with_env(|env| -> jni::errors::Result<Option<JString<'local>>> {
            let path = path.mutf8_chars(env)?.to_string();
            Ok(Some(env.new_string(detect_format_label(&path))?))
        })
        .resolve_with::<LogContextErrorAndDefault, _>(|| method_context("detectFormat"));
    match label {
        Some(js) => js.into_raw(),
        None => std::ptr::null_mut(),
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_rodroid_il2cppdumper_utils_DumperBridge_getDefaultConfig<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> jstring {
    let json = unowned_env
        .with_env(|env| -> jni::errors::Result<Option<JString<'local>>> {
            Ok(Some(env.new_string(DEFAULT_CONFIG)?))
        })
        .resolve_with::<LogContextErrorAndDefault, _>(|| method_context("getDefaultConfig"));
    match json {
        Some(js) => js.into_raw(),
        None => std::ptr::null_mut(),
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_rodroid_il2cppdumper_utils_DumperBridge_dumpIl2Cpp<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    binary_path: JString<'local>,
    metadata_path: JString<'local>,
    output_dir: JString<'local>,
    config_json: JString<'local>,
    callback: JObject<'local>,
) -> jstring {
    let out = unowned_env
        .with_env(|env| -> jni::errors::Result<Option<JString<'local>>> {
            let get_str = |env: &mut Env<'local>, s: &JString<'local>| -> String {
                s.mutf8_chars(env).map(|c| c.to_string()).unwrap_or_default()
            };
            let binary_path = get_str(env, &binary_path);
            let metadata_path = get_str(env, &metadata_path);
            let mut output_dir = get_str(env, &output_dir);
            let config_json = get_str(env, &config_json);

            if binary_path.is_empty() || metadata_path.is_empty() {
                return Ok(Some(env.new_string(
                    "Error: binary path and metadata path are required",
                )?));
            }
            if output_dir.is_empty() {
                output_dir = "/data/local/tmp/il2cpp_dump_out".to_string();
            }
            let _ = std::fs::create_dir_all(&output_dir);
            let callback = env.new_global_ref(callback)?;
            call_callback_log(
                env,
                &callback,
                "Engine: il2cpp-dumper-rs 8.5 (in-process arm64)",
            );

            let cfg_body = if config_json.trim().is_empty() {
                DEFAULT_CONFIG.to_string()
            } else {
                config_json
            };
            let cfg_path = PathBuf::from(&output_dir)
                .join(format!(".il2cpp_dumper_config_{}.json", std::process::id()));
            if let Err(e) = std::fs::write(&cfg_path, cfg_body) {
                return Ok(Some(env.new_string(format!(
                    "Error: cannot write config: {e}"
                ))?));
            }

            let before: Vec<u32> = dump_dirs(&output_dir).into_iter().map(|(n, _)| n).collect();
            let args = vec![
                "il2cpp_dumper".to_string(),
                binary_path,
                metadata_path,
                "-o".to_string(),
                output_dir.clone(),
                "--config".to_string(),
                cfg_path.to_string_lossy().to_string(),
            ];
            let (res, lines) = run_cli_captured(args);
            let _ = std::fs::remove_file(&cfg_path);
            for line in &lines {
                call_callback_log(env, &callback, line);
            }

            let result = match res {
                Ok(()) => {
                    let chosen = newest_new_dump_dir(&output_dir, &before);
                    let dump_cs = chosen.as_ref().map(|d| d.join("dump.cs"));
                    if let Some(p) = dump_cs.as_ref().filter(|p| p.exists()) {
                        p.to_string_lossy().to_string()
                    } else if let Some(d) = chosen {
                        d.to_string_lossy().to_string()
                    } else {
                        "Error: dumper finished but no Dump output directory was created"
                            .to_string()
                    }
                }
                Err(e) => format!("Error: {e}"),
            };
            if !result.starts_with("Error") {
                call_callback_log(env, &callback, "Dump completed successfully");
            }
            Ok(Some(env.new_string(&result)?))
        })
        .resolve_with::<LogContextErrorAndDefault, _>(|| method_context("dumpIl2Cpp"));
    match out {
        Some(js) => js.into_raw(),
        None => std::ptr::null_mut(),
    }
}

static PANIC_HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);
static CRASH_LOG_PATH: Mutex<Option<String>> = Mutex::new(None);

fn install_panic_hook(log_path: String) {
    if PANIC_HOOK_INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    *CRASH_LOG_PATH.lock().unwrap_or_else(|e| e.into_inner()) = Some(log_path);
    let prev_hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        if let Some(path) = CRASH_LOG_PATH
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            let _ = std::fs::write(path, format!("Native panic: {info}\n"));
        }
        prev_hook(info);
    }));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_rodroid_il2cppdumper_utils_DumperBridge_initCrashHandler<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    log_path: JString<'local>,
) {
    let _ = unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            let path = log_path.mutf8_chars(env)?.to_string();
            if !path.is_empty() {
                install_panic_hook(path);
            }
            Ok(())
        })
        .resolve_with::<LogContextErrorAndDefault, _>(|| method_context("initCrashHandler"));
}
