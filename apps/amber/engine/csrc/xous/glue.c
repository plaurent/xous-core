/* glue.c - the engine's entry points for the Rust side (src/lib.rs).
 * Amber - GNU AGPLv3 - see ../../LICENSE and ../../NOTICE
 *
 * On top of amber_wasm.c's amber_init/amber_eval, this adds what a browser
 * gets for free from JS exceptions: a way back out. Amber ends the process on
 * `\\`, on an out-of-memory, and on its internal consistency checks, all via
 * exit() -> js_exit(). Here js_exit() longjmps back to whichever amb_xous_*
 * call is running, which returns the exit code to Rust. The REPL keeps going;
 * the caller decides what to tell the user. (An exit from deep inside the
 * interpreter can leave it with leaked or half-built state, as in the
 * browser; Rust offers a restart.)
 *
 * The other js_* imports -- js_out js_log js_alloc js_free js_time -- are
 * #[no_mangle] Rust functions in src/lib.rs.
 */
#include "../a.h"
#include <sys/time.h>
#include <fcntl.h>

/* ---- setjmp/longjmp ------------------------------------------------------
 * No libc here, so a minimal pair for the two targets: callee-saved registers,
 * sp and the return address. */
#if defined(__riscv) && __riscv_xlen == 32
typedef unsigned long amb_jmp_buf[16];   /* ra sp s0..s11 */
__asm__(
    ".text\n.globl amb_setjmp\n.type amb_setjmp,@function\n.p2align 2\n"
    "amb_setjmp:\n"
    " sw ra,0(a0)\n sw sp,4(a0)\n sw s0,8(a0)\n sw s1,12(a0)\n"
    " sw s2,16(a0)\n sw s3,20(a0)\n sw s4,24(a0)\n sw s5,28(a0)\n"
    " sw s6,32(a0)\n sw s7,36(a0)\n sw s8,40(a0)\n sw s9,44(a0)\n"
    " sw s10,48(a0)\n sw s11,52(a0)\n li a0,0\n ret\n"
    ".globl amb_longjmp\n.type amb_longjmp,@function\n.p2align 2\n"
    "amb_longjmp:\n"
    " lw ra,0(a0)\n lw sp,4(a0)\n lw s0,8(a0)\n lw s1,12(a0)\n"
    " lw s2,16(a0)\n lw s3,20(a0)\n lw s4,24(a0)\n lw s5,28(a0)\n"
    " lw s6,32(a0)\n lw s7,36(a0)\n lw s8,40(a0)\n lw s9,44(a0)\n"
    " lw s10,48(a0)\n lw s11,52(a0)\n"
    " seqz a0,a1\n add a0,a0,a1\n ret\n");
#elif defined(__aarch64__)
typedef unsigned long long amb_jmp_buf[22];   /* x19..x30 sp d8..d15 */
#if defined(__APPLE__)
#define AMB_SYM(x) "_" #x
#else
#define AMB_SYM(x) #x
#endif
__asm__(
    ".text\n.globl " AMB_SYM(amb_setjmp) "\n.p2align 2\n"
    AMB_SYM(amb_setjmp) ":\n"
    " stp x19,x20,[x0,#0]\n stp x21,x22,[x0,#16]\n stp x23,x24,[x0,#32]\n"
    " stp x25,x26,[x0,#48]\n stp x27,x28,[x0,#64]\n stp x29,x30,[x0,#80]\n"
    " mov x16,sp\n str x16,[x0,#96]\n"
    " stp d8,d9,[x0,#104]\n stp d10,d11,[x0,#120]\n stp d12,d13,[x0,#136]\n stp d14,d15,[x0,#152]\n"
    " mov w0,#0\n ret\n"
    ".globl " AMB_SYM(amb_longjmp) "\n.p2align 2\n"
    AMB_SYM(amb_longjmp) ":\n"
    " ldp x19,x20,[x0,#0]\n ldp x21,x22,[x0,#16]\n ldp x23,x24,[x0,#32]\n"
    " ldp x25,x26,[x0,#48]\n ldp x27,x28,[x0,#64]\n ldp x29,x30,[x0,#80]\n"
    " ldr x16,[x0,#96]\n mov sp,x16\n"
    " ldp d8,d9,[x0,#104]\n ldp d10,d11,[x0,#120]\n ldp d12,d13,[x0,#136]\n ldp d14,d15,[x0,#152]\n"
    " cmp w1,#0\n csinc w0,w1,wzr,ne\n ret\n");
#else
#error "amber engine: no setjmp/longjmp for this target (add one to glue.c)"
#endif
int amb_setjmp(amb_jmp_buf b) __attribute__((returns_twice));
void amb_longjmp(amb_jmp_buf b, int v) __attribute__((noreturn));

/* RV32 has no 64-bit atomics, so clang calls these for the 64-bit __atomic_*
 * in m.c/parallel.c. The engine runs on one thread: plain accesses will do. */
#if defined(__riscv) && __riscv_xlen == 32
unsigned long long __atomic_load_8(const volatile void *p, int order) {
    (void)order;
    return *(const volatile unsigned long long *)p;
}
void __atomic_store_8(volatile void *p, unsigned long long v, int order) {
    (void)order;
    *(volatile unsigned long long *)p = v;
}
#endif

/* ---- the way out ---------------------------------------------------------- */
static amb_jmp_buf *g_jb;
void amb_host_fatal(int code);   /* Rust: exit() outside of any amb_xous_* call */

void js_exit(int code) {
    if (g_jb) amb_longjmp(*g_jb, code + 1);   /* +1: setjmp's 0 means "first pass" */
    amb_host_fatal(code);
    for (;;) {}
}

/* errno, which the stubs set and nothing reads back */
int errno;
char **environ;

/* no stdin: every line arrives through amb_xous_eval */
int js_in(void *a, unsigned long n) { (void)a; (void)n; return 0; }

/* the screen isn't a terminal: no ANSI escapes */
int isatty(int fd) { (void)fd; return 0; }

/* the terminal size, for plots: the screen's text grid, from Rust (amb_host_winsize) */
#include <sys/ioctl.h>
#include <stdarg.h>
void amb_host_winsize(unsigned short *cols, unsigned short *rows);
int ioctl(int fd, unsigned long req, ...) {
    if (req != TIOCGWINSZ) return -1;
    va_list ap; va_start(ap, req);
    struct winsize *w = va_arg(ap, struct winsize *);
    va_end(ap);
    *w = (struct winsize){0};
    amb_host_winsize(&w->ws_col, &w->ws_row);
    return w->ws_col ? 0 : -1;
}

/* ---- what the wasm build gets elsewhere ---------------------------------- */
/* the line editor's status bar (ln.c, not in this build) */
void am_ln_sb_capture(const char *s, unsigned long n) { (void)s; (void)n; }
double am_ln_exec_ms(void) {
    static long long t0;
    struct timeval tv;
    gettimeofday(&tv, 0);
    long long ms = (long long)tv.tv_sec * 1000 + tv.tv_usec / 1000;
    if (!t0) t0 = ms;
    return (double)(ms - t0);
}
/* the browser's JavaScript eval (.js): nothing to run it here */
unsigned js_eval(char *s, unsigned m, char *r, unsigned n) { (void)s; (void)m; (void)r; (void)n; return 0; }

char *strcpy(char *restrict d, const char *restrict s) { char *p = d; while ((*p++ = *s++)) {} return d; }
char *strncpy(char *restrict d, const char *restrict s, size_t n) {
    size_t i = 0;
    for (; i < n && s[i]; i++) d[i] = s[i];
    for (; i < n; i++) d[i] = 0;
    return d;
}

/* qsort: a heapsort (no recursion, no allocation; the callers sort small arrays) */
static void q_swap(char *a, char *b, size_t w) { while (w--) { char t = *a; *a++ = *b; *b++ = t; } }
static void q_sift(char *b, size_t i, size_t n, size_t w, int (*c)(const void *, const void *)) {
    for (;;) {
        size_t l = 2 * i + 1, m = i;
        if (l < n && c(b + l * w, b + m * w) > 0) m = l;
        if (l + 1 < n && c(b + (l + 1) * w, b + m * w) > 0) m = l + 1;
        if (m == i) return;
        q_swap(b + i * w, b + m * w, w);
        i = m;
    }
}
void qsort(void *base, size_t n, size_t w, int (*c)(const void *, const void *)) {
    char *b = base;
    if (n < 2 || !w) return;
    for (size_t i = n / 2; i-- > 0;) q_sift(b, i, n, w, c);
    for (size_t e = n - 1; e > 0; e--) { q_swap(b, b + e * w, w); q_sift(b, 0, e, w, c); }
}

/* ---- environment: AMBER_DIAG and the like, set by the host ----------------- */
static struct { char k[24], v[24]; } g_env[8];
char *amb_xous_getenv(const char *k) {
    for (int i = 0; i < 8; i++) if (g_env[i].k[0] && !strcmp(g_env[i].k, k)) return g_env[i].v;
    return 0;
}
int amb_xous_setenv(const char *k, const char *v) {
    if (strlen(k) >= sizeof g_env[0].k || strlen(v) >= sizeof g_env[0].v) return -1;
    int f = -1;
    for (int i = 0; i < 8; i++) {
        if (g_env[i].k[0] && !strcmp(g_env[i].k, k)) { f = i; break; }
        if (!g_env[i].k[0] && f < 0) f = i;
    }
    if (f < 0) return -1;
    strcpy(g_env[f].k, k);
    strcpy(g_env[f].v, v);
    return 0;
}

/* ---- entry points --------------------------------------------------------- */
void amber_init(void);
void *amber_inbuf(void);
void amber_eval(void);
int vfsadd(S p, C *a, N n);
#define INBUF_SZ (1 << 13)   /* amber_wasm.c's g_inbuf, in the xous build */

/* each returns -1 when the call ran to completion, else the exit code it ended with */
#define PROTECT(body) do {                         \
        amb_jmp_buf jb, *outer = g_jb;             \
        int r = amb_setjmp(jb);                    \
        if (r) { g_jb = outer; return r - 1; }     \
        g_jb = &jb;                                \
        body;                                      \
        g_jb = outer;                              \
        return -1;                                 \
    } while (0)

/* the standard library, then the settings a small screen needs: no ANSI colour,
 * tables drawn in ASCII (the device fonts have no box-drawing glyphs), and
 * values shown as the REPL shows them */
/* set by the host (any thread) to stop the running line: b.c run() checks it */
volatile int amb_intr;
void amb_vmark(void);   /* m.c */
void amb_xous_interrupt(int on) { amb_intr = on; }

int amb_xous_init(void) {
    PROTECT({
        amber_init();
        A r = evs("COLOR:0;GRID:`clean", 0);
        if (r) mr(r);
        amqshow = 1;
        amb_vmark();   /* \v lists only what comes after this */
    });
}

static void set_inbuf(const char *s, unsigned long n) {
    char *b = amber_inbuf();
    if (n > INBUF_SZ - 1) n = INBUF_SZ - 1;
    MC(b, s, n);
    b[n] = 0;
}

/* One REPL line, as the native REPL runs it: bare qSQL (`select .. from t`)
 * rewritten by qsql.k's qrw, then evaluated with its value shown the way the
 * REPL shows it (s.c out(), with amqshow on: tables through amfmt, cut to the
 * screen's width). Unlike amber_eval()'s `wprint(. qrw "..")`, an error's
 * trace then shows only the user's line, not that wrapper as well. */
extern int amqshow;
static char g_rw[2 * INBUF_SZ + 16], g_line[INBUF_SZ];
/* pre "line" post into g_rw, the line escaped as a k string */
static void quote(const char *pre, const char *line, const char *post) {
    char *o = g_rw;
    while (*pre) *o++ = *pre++;
    for (const char *p = line; *p; p++) {
        if (*p == '\\' || *p == '"') *o++ = '\\';
        else if (*p == '\n') { *o++ = '\\'; *o++ = 'n'; continue; }
        *o++ = *p;
    }
    while (*post) *o++ = *post++;
    *o = 0;
}
static void eval_line(const char *line) {
    quote("qrw \"", line, "\"");
    A r = evs(g_rw, 0);   /* the rewritten line; 0 if qrw failed (no message: r=0) */
    const char *run = line;
    if (r && _tC(r) && _n(r) < INBUF_SZ) {
        MC(g_line, _C(r), _n(r));
        g_line[_n(r)] = 0;
        run = g_line;
    }
    if (r) mr(r);
    if (run[0] == '\\' && run[1] == 'l' && run[2] == ' ') {
        /* \l of a file that isn't there says nothing; say so (opening it also
         * fetches it from edlin's files, if that's where it is) */
        const char *f = run + 3;
        while (*f == ' ') f++;
        int fd = *f ? open(f, O_RDONLY) : -1;
        if (fd < 0) {
            static const char m1[] = "'", m2[] = ": no such program (F1 lists edlin's)\n";
            write(2, m1, 1); write(2, f, strlen(f)); write(2, m2, sizeof m2 - 1);
            return;
        }
        close(fd);
    }
    if (*run == '\\') {
        /* \l \t \v ...: the REPL's commands are val's (.), not evs's */
        quote(".\"", run, "\"");
        run = g_rw;
    }
    evs(run, 1);   /* prints the value or the error; returns the unit */
}

int amb_xous_eval(const char *s, unsigned long n) { amb_intr = 0; set_inbuf(s, n); PROTECT(eval_line(amber_inbuf())); }

/* run a script from the file store, as `\l name`: its errors print, its values don't */
int amb_xous_load(const char *s, unsigned long n) {
    amb_intr = 0;
    set_inbuf(s, n);
    PROTECT({ A r = bsl(amber_inbuf()); if (r) mr(r); else epr(0); });
}

/* put (or replace) a file in the store; the bytes must stay valid (Rust allocates them with js_alloc) */
int amb_xous_addfile(const char *name, char *a, unsigned long n) { return vfsadd(name, a, n); }
