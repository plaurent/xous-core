/* minimal sys/ioctl.h -- added for the Xous build: i.c sizes its plots to the
 * terminal with TIOCGWINSZ, answered from the host's screen size (glue.c). */
#ifndef WSYS_SYS_IOCTL_H
#define WSYS_SYS_IOCTL_H
#define TIOCGWINSZ 0x5413
struct winsize { unsigned short ws_row, ws_col, ws_xpixel, ws_ypixel; };
int ioctl(int fd, unsigned long req, ...);
#endif
