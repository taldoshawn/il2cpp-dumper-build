// JNI shim: preserves the Rodroid DumperBridge API while delegating the
// actual dump to the fixed il2cpp-dumper-rs 8.5 arm64 CLI bundled as
// libdumper_cli.so in the same native library directory.
#define _GNU_SOURCE
#include <jni.h>
#include <dlfcn.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static const char *DEFAULT_CONFIG =
    "{\"dumpMethod\":true,\"dumpField\":true,\"dumpProperty\":true,\"dumpAttribute\":true,"
    "\"dumpMethodOffset\":true,\"dumpFieldOffset\":true,\"dumpTypeDefIndex\":true,"
    "\"dumpAssemblyName\":true,\"generateStruct\":false,\"generateDummyDll\":false,"
    "\"splitDumpPerType\":false,\"generateGenericsDump\":false,"
    "\"generateCppScaffold\":false,\"generateUnityHeaders\":false,"
    "\"methodBodyMode\":\"off\",\"ilRecovery\":false,"
    "\"dumpStaticFieldMetadata\":false}";

JNIEXPORT jstring JNICALL
Java_com_rodroid_il2cppdumper_utils_DumperBridge_dumpIl2Cpp(
    JNIEnv *, jobject, jstring, jstring, jstring, jstring, jobject);

static char *dup_jstring(JNIEnv *env, jstring js) {
    if (!js) return strdup("");
    const char *utf = (*env)->GetStringUTFChars(env, js, NULL);
    if (!utf) return strdup("");
    char *out = strdup(utf);
    (*env)->ReleaseStringUTFChars(env, js, utf);
    return out ? out : strdup("");
}

static jstring new_jstring(JNIEnv *env, const char *s) {
    if (!s) s = "";
    /* Keep the string pure ASCII: NewStringUTF is modified-UTF-8, while the
       CLI banner contains box drawing / emoji code points. */
    size_t n = strlen(s);
    char *ascii = (char *)malloc(n + 1);
    if (!ascii) return (*env)->NewStringUTF(env, "");
    size_t w = 0;
    for (size_t i = 0; i < n; i++) {
        unsigned char ch = (unsigned char)s[i];
        if (ch == '\t') ch = ' ';
        if (ch >= 0x20 && ch < 0x7f) ascii[w++] = (char)ch;
        else if (ch >= 0x80) { ascii[w++] = '?'; while (i + 1 < n && ((unsigned char)s[i + 1] & 0xc0) == 0x80) i++; }
    }
    ascii[w] = 0;
    jstring out = (*env)->NewStringUTF(env, ascii);
    free(ascii);
    return out;
}

static void jni_log(JNIEnv *env, jobject cb, const char *msg) {
    if (!cb || !msg) return;
    if ((*env)->PushLocalFrame(env, 16) != 0) return;
    jclass cls = (*env)->GetObjectClass(env, cb);
    if (cls) {
        jmethodID mid = (*env)->GetMethodID(env, cls, "onLog", "(Ljava/lang/String;)V");
        if (mid) {
            jstring s = (*env)->NewStringUTF(env, msg);
            if (s) {
                (*env)->CallVoidMethod(env, cb, mid, s);
            }
        }
        if ((*env)->ExceptionCheck(env)) (*env)->ExceptionClear(env);
    }
    (*env)->PopLocalFrame(env, NULL);
}

static void clean_line(char *s) {
    char *r = s, *w = s;
    while (*r) {
        unsigned char c = (unsigned char)*r;
        if (c == 0x1b) {
            r++;
            if (*r == '[') {
                r++;
                while (*r && !(*r >= 0x40 && *r <= 0x7e)) r++;
                if (*r) r++;
            } else if (*r) {
                r++;
            }
            continue;
        }
        if (c == '\t') c = ' ';
        if (c >= 0x20 && c < 0x7f) { *w++ = (char)c; r++; }
        else if (c >= 0x80) { *w++ = '?'; r++; while (((unsigned char)*r & 0xc0) == 0x80) r++; }
        else r++;
    }
    *w = 0;
    while (w > s && (w[-1] == ' ' || w[-1] == '\r')) *--w = 0;
    while (*s == ' ') s++;
    if (*s == 0) return;
    memmove(s, s, strlen(s) + 1);
}

static void mkdir_p(const char *path) {
    char tmp[2048];
    if (!path || !*path) return;
    snprintf(tmp, sizeof(tmp), "%s", path);
    size_t len = strlen(tmp);
    if (len == 0) return;
    if (tmp[len - 1] == '/') tmp[len - 1] = 0;
    for (char *p = tmp + 1; *p; p++) {
        if (*p == '/') {
            *p = 0;
            mkdir(tmp, 0755);
            *p = '/';
        }
    }
    mkdir(tmp, 0755);
}

static void newest_dump_dir(const char *base, time_t start, char *out, size_t outsz) {
    out[0] = 0;
    DIR *d = opendir(base);
    if (!d) return;
    struct dirent *de;
    long best_n = -1;
    time_t best_t = 0;
    char fallback[2048] = "";
    long fallback_n = -1;
    while ((de = readdir(d)) != NULL) {
        if (strncmp(de->d_name, "Dump", 4) != 0) continue;
        char *end = NULL;
        long n = strtol(de->d_name + 4, &end, 10);
        if (end == de->d_name + 4 || (end && *end != 0)) continue;
        char p[2048];
        snprintf(p, sizeof(p), "%s/%s", base, de->d_name);
        struct stat st;
        if (stat(p, &st) != 0 || !S_ISDIR(st.st_mode)) continue;
        if (n > fallback_n) { fallback_n = n; snprintf(fallback, sizeof(fallback), "%s", p); }
        if (st.st_mtime >= start - 2) {
            if (n > best_n || (n == best_n && st.st_mtime >= best_t)) {
                best_n = n;
                best_t = st.st_mtime;
                snprintf(out, outsz, "%s", p);
            }
        }
    }
    closedir(d);
    if (!out[0] && fallback[0]) snprintf(out, outsz, "%s", fallback);
}

JNIEXPORT jstring JNICALL
Java_com_rodroid_il2cppdumper_utils_DumperBridge_detectFormat(
    JNIEnv *env, jobject thiz, jstring path) {
    (void)thiz;
    char *p = dup_jstring(env, path);
    unsigned char h[8] = {0};
    size_t len = 0;
    FILE *f = fopen(p, "rb");
    if (f) {
        len = fread(h, 1, sizeof(h), f);
        fclose(f);
    }
    free(p);
    const char *res = "Unknown";
    if (len >= 4) {
        uint32_t m32 = (uint32_t)h[0] | ((uint32_t)h[1] << 8) | ((uint32_t)h[2] << 16) | ((uint32_t)h[3] << 24);
        uint16_t m16 = (uint16_t)(h[0] | (h[1] << 8));
        if (m32 == 0xFAB11BAFu) res = "Metadata";
        else if (m32 == 0x464C457Fu) res = (len >= 5 && h[4] == 2) ? "ELF64" : "ELF32";
        else if (m32 == 0xFEEDFACFu) res = "MachO64";
        else if (m32 == 0xFEEDFACEu) res = "MachO32";
        else if (m32 == 0xBEBAAFu || m32 == 0xBEBAFECAu) res = "Fat Mach-O";
        else if (m32 == 0x304F534Eu) res = "NSO";
        else if (m32 == 0x6D736100u) res = "WASM";
        else if (m16 == 0x5A4Du) res = "PE";
    }
    return new_jstring(env, res);
}

JNIEXPORT jstring JNICALL
Java_com_rodroid_il2cppdumper_utils_DumperBridge_getDefaultConfig(
    JNIEnv *env, jobject thiz) {
    (void)thiz;
    return new_jstring(env, DEFAULT_CONFIG);
}

JNIEXPORT void JNICALL
Java_com_rodroid_il2cppdumper_utils_DumperBridge_initCrashHandler(
    JNIEnv *env, jobject thiz, jstring logPath) {
    (void)thiz;
    char *p = dup_jstring(env, logPath);
    if (p && *p) {
        FILE *f = fopen(p, "a");
        if (f) {
            fputs("native crash handler active\n", f);
            fclose(f);
        }
    }
    free(p);
}

JNIEXPORT jstring JNICALL
Java_com_rodroid_il2cppdumper_utils_DumperBridge_dumpIl2Cpp(
    JNIEnv *env, jobject thiz, jstring jbinary, jstring jmetadata,
    jstring joutput, jstring jconfig, jobject callback) {
    (void)thiz;
    char *binary = dup_jstring(env, jbinary);
    char *metadata = dup_jstring(env, jmetadata);
    char *output = dup_jstring(env, joutput);
    char *config = dup_jstring(env, jconfig);

    if (!*binary || !*metadata) {
        free(binary); free(metadata); free(output); free(config);
        return new_jstring(env, "Error: binary path and metadata path are required");
    }
    if (!*output) {
        free(output);
        output = strdup("/data/local/tmp/il2cpp_dump_out");
    }
    mkdir_p(output);

    char cli[2048];
    cli[0] = 0;
    Dl_info info;
    if (dladdr((void *)&Java_com_rodroid_il2cppdumper_utils_DumperBridge_dumpIl2Cpp, &info) &&
        info.dli_fname && info.dli_fname[0]) {
        snprintf(cli, sizeof(cli), "%s", info.dli_fname);
        char *slash = strrchr(cli, '/');
        if (slash) {
            *slash = 0;
            snprintf(cli, sizeof(cli), "%s/libdumper_cli.so", cli);
        }
    }
    if (!cli[0] || access(cli, X_OK) != 0) {
        char msg[2304];
        snprintf(msg, sizeof(msg), "Error: dumper CLI not found beside JNI shim (%s)", cli[0] ? cli : "?");
        free(binary); free(metadata); free(output); free(config);
        return new_jstring(env, msg);
    }

    char cfgpath[2048];
    snprintf(cfgpath, sizeof(cfgpath), "%s/.il2cpp_dumper_config.json", output);
    FILE *cf = fopen(cfgpath, "wb");
    if (cf) {
        const char *body = (*config ? config : DEFAULT_CONFIG);
        fwrite(body, 1, strlen(body), cf);
        fclose(cf);
    }

    time_t start = time(NULL);
    int pipefd[2];
    if (pipe(pipefd) != 0) {
        unlink(cfgpath);
        free(binary); free(metadata); free(output); free(config);
        return new_jstring(env, "Error: pipe() failed");
    }
    pid_t pid = fork();
    if (pid == 0) {
        close(pipefd[0]);
        dup2(pipefd[1], STDOUT_FILENO);
        dup2(pipefd[1], STDERR_FILENO);
        close(pipefd[1]);
        int devnull = open("/dev/null", O_RDONLY);
        if (devnull >= 0) {
            dup2(devnull, STDIN_FILENO);
            close(devnull);
        }
        execl(cli, cli, binary, metadata, "-o", output, "--config", cfgpath, (char *)NULL);
        dprintf(STDERR_FILENO, "Error: cannot execute dumper CLI: %s\n", strerror(errno));
        _exit(127);
    }
    close(pipefd[1]);
    if (pid < 0) {
        close(pipefd[0]);
        unlink(cfgpath);
        free(binary); free(metadata); free(output); free(config);
        return new_jstring(env, "Error: fork() failed");
    }

    FILE *fp = fdopen(pipefd[0], "r");
    char line[2048];
    char lastlog[768];
    lastlog[0] = 0;
    size_t ll = 0;
    if (fp) {
        int ch;
        while ((ch = fgetc(fp)) != EOF) {
            if (ch == '\r' || ch == '\n') {
                line[ll] = 0;
                clean_line(line);
                if (line[0]) {
                    jni_log(env, callback, line);
                    snprintf(lastlog, sizeof(lastlog), "%s", line);
                }
                ll = 0;
            } else if (ll + 1 < sizeof(line)) {
                line[ll++] = (char)ch;
            }
        }
        if (ll > 0) {
            line[ll] = 0;
            clean_line(line);
            if (line[0]) {
                jni_log(env, callback, line);
                snprintf(lastlog, sizeof(lastlog), "%s", line);
            }
        }
        fclose(fp);
    }
    int status = 0;
    while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {}
    unlink(cfgpath);

    char result[2304];
    if (WIFEXITED(status) && WEXITSTATUS(status) == 0) {
        char outdir[2048];
        newest_dump_dir(output, start, outdir, sizeof(outdir));
        snprintf(result, sizeof(result), "%s", outdir[0] ? outdir : output);
        jni_log(env, callback, "Dump completed successfully");
    } else {
        int code = WIFEXITED(status) ? WEXITSTATUS(status) : -1;
        snprintf(result, sizeof(result), "Error: dumper failed (exit %d). %s", code, lastlog);
    }
    free(binary); free(metadata); free(output); free(config);
    return new_jstring(env, result);
}
