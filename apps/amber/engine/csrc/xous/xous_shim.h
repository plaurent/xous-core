/* xous_shim.h - force-included (-include) ahead of every Amber source in the
 * Xous build. Amber - GNU AGPLv3 - see ../../LICENSE and ../../NOTICE
 *
 * The engine is Amber's wasm32 build (-Dwasm: no threads, no sockets, an
 * in-memory file store, a small libc of its own in wasmlibc.c) with -Dxous
 * on top. Two things make that build safe to link into a Rust process:
 *
 * 1. Every libc function the wasm build defines for itself is renamed here to
 *    amb_*, so it can't collide with the host's libc (hosted mode on macOS /
 *    Linux) or with anything Rust's std exports (on the device). The few that
 *    are left alone -- memcpy memmove memset memcmp strlen and the math
 *    functions -- are not defined by Amber in this build (see the xous #ifs in
 *    0.c and wasmlibc.c); they come from compiler_builtins on the device and
 *    from libc/libm when hosted.
 *
 * 2. There's no C thread-local storage: on the device the tp register belongs
 *    to Xous's Rust std, and a tp-relative C access would read its data. The
 *    engine only ever runs on one thread, so thread-locals become globals.
 */
#ifndef AMB_XOUS_SHIM_H
#define AMB_XOUS_SHIM_H

#define __thread
#define _Thread_local

/* <unistd.h> <fcntl.h> <sys/stat.h> <sys/mman.h> <sys/time.h> <time.h> */
#define open amb_open
#define close amb_close
#define read amb_read
#define write amb_write
#define lseek amb_lseek
#define pwrite amb_pwrite
#define fstat amb_fstat
#define stat amb_stat
#define mmap amb_mmap
#define munmap amb_munmap
#define gettimeofday amb_gettimeofday
#define clock_gettime amb_clock_gettime
#define time amb_time
#define sysconf amb_sysconf
#define ioctl amb_ioctl
#define isatty amb_isatty
#define getcwd amb_getcwd
#define chdir amb_chdir
#define dup amb_dup
#define dup2 amb_dup2
#define execve amb_execve
#define fork amb_fork
#define pipe amb_pipe
#define ftruncate amb_ftruncate
#define wait4 amb_wait4
#define environ amb_environ
#define errno amb_errno
/* sockets, dlopen, directories: all stubs in this build */
#define socket amb_socket
#define setsockopt amb_setsockopt
#define connect amb_connect
#define dlopen amb_dlopen
#define dlsym amb_dlsym
#define dlclose amb_dlclose
#define dlerror amb_dlerror
#define fdopendir amb_fdopendir
#define readdir amb_readdir
#define closedir amb_closedir
/* <stdlib.h> */
#define exit amb_exit
#define _exit amb__exit
#define malloc amb_malloc
#define calloc amb_calloc
#define realloc amb_realloc
#define free amb_free
#define posix_memalign amb_posix_memalign
#define getenv amb_getenv
#define strtod amb_strtod
#define strtoll amb_strtoll
#define qsort amb_qsort
/* Amber calls qsort without <stdlib.h> (a.h's one-letter macros would mangle it), relying on
 * the compiler knowing the library function; amb_qsort it doesn't know, so declare it */
void amb_qsort(void *, __SIZE_TYPE__, __SIZE_TYPE__, int (*)(const void *, const void *));
/* <string.h>, the parts Amber defines itself */
#define memchr amb_memchr
#define memmem amb_memmem
#define strchr amb_strchr
#define strchrnul amb_strchrnul
#define strstr amb_strstr
#define strcmp amb_strcmp
#define strncmp amb_strncmp
#define strcat amb_strcat
#define strcpy amb_strcpy
#define strncpy amb_strncpy
#define strrchr amb_strrchr
#define strdup amb_strdup
#define strpbrk amb_strpbrk
/* <stdio.h> */
#define printf amb_printf
#define fprintf amb_fprintf
#define vfprintf amb_vfprintf
#define snprintf amb_snprintf
#define vsnprintf amb_vsnprintf
#define sprintf amb_sprintf
#define fopen amb_fopen
#define fclose amb_fclose
#define fread amb_fread
#define fwrite amb_fwrite
#define fgets amb_fgets
#define fputs amb_fputs
#define fputc amb_fputc
#define puts amb_puts
#define putchar amb_putchar
#define remove amb_remove
#define fflush amb_fflush
#define fseek amb_fseek
#define ftell amb_ftell
/* <pthread.h>: wasmlibc.c runs the "thread" inline */
#define pthread_create amb_pthread_create
#define pthread_join amb_pthread_join

#endif
