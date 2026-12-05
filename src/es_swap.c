/* The ES-renderer write hook for rust-modules/src/player/es_carrier.rs.
 *
 * LG's libkadaptor runs in this process and writes IEC 61937 bursts into its ES renderer with
 * ioctl(fd, 0x40285207, arg). The executable exports this ioctl (Makefile: --export-dynamic-symbol),
 * so that call binds here; every call is forwarded with the raw syscall.
 *
 * Only while a playback has armed the carrier (nj_es_armed, set by es_carrier::set_on, and only on
 * the firmware the layout was measured on) is the argument read at all. An ES-renderer write
 * (word 8 == 1) is then offered to nj_es_swap, which may point words 0 and 2 at a queued burst;
 * nj_es_swap_done puts liblxa's own words back after the syscall.
 *
 * cx-webos5-probe: while nj_es_trace_fd >= 0 (es_carrier.rs; set only by a devtriggers build, see
 * es_carrier::trace_start) every ioctl this process makes through the exported symbol is counted
 * per (fd, request), the first sighting of each pair is logged with its device path, and every
 * '_IOC_TYPE == R' (LG audio renderer) call is logged with the ten argument words for the first
 * TRACE_FIRST calls of that request, then every TRACE_EVERY-th. Read-only: nothing is changed. */
#include <stdarg.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

extern volatile int nj_es_armed;
void nj_es_swap(unsigned *w);
void nj_es_swap_done(unsigned *w, int ret);

extern volatile int nj_es_trace_fd;

#define TRACE_SLOTS 512
#define TRACE_FIRST 48
#define TRACE_EVERY 500
static struct {
    unsigned long req;
    int fd;
    unsigned count;
    unsigned errors;
} trace_slot[TRACE_SLOTS];
static volatile int trace_lock;
static unsigned trace_overflow;
static unsigned trace_r_overflow;

static void trace_line(const char *s, int n) {
    int fd = nj_es_trace_fd;
    if (fd >= 0 && n > 0)
        (void)!write(fd, s, (size_t)n);
}

static void trace(int fd, unsigned long req, const unsigned *w, int ret) {
    char line[400];
    unsigned count = 0;
    int first = 0;
    while (__sync_lock_test_and_set(&trace_lock, 1))
        ;
    int i;
    for (i = 0; i < TRACE_SLOTS && trace_slot[i].count; i++)
        if (trace_slot[i].req == req && trace_slot[i].fd == fd)
            break;
    if (i == TRACE_SLOTS) {
        trace_overflow++;
        if (((req >> 8) & 0xff) == 'R')
            count = ++trace_r_overflow;
    } else {
        if (!trace_slot[i].count) {
            trace_slot[i].req = req;
            trace_slot[i].fd = fd;
            first = 1;
        }
        count = ++trace_slot[i].count;
        if (ret < 0)
            trace_slot[i].errors++;
    }
    __sync_lock_release(&trace_lock);
    if (first) {
        char path[96], link[32];
        snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
        ssize_t n = readlink(link, path, sizeof path - 1);
        path[n > 0 ? n : 0] = 0;
        trace_line(line, snprintf(line, sizeof line, "ioctl new fd=%d dev=%s req=0x%08lx type=%c nr=%lu size=%lu dir=%lu\n",
                                  fd, path, req, (int)((req >> 8) & 0xff) >= 0x20 ? (int)((req >> 8) & 0xff) : '?',
                                  req & 0xff, (req >> 16) & 0x3fff, (req >> 30) & 3));
    }
    if (((req >> 8) & 0xff) != 'R' || !count || (count > TRACE_FIRST && count % TRACE_EVERY))
        return;
    if (!w) {
        trace_line(line, snprintf(line, sizeof line, "ioctl R fd=%d req=0x%08lx n=%u ret=%d armed=%d\n", fd, req, count,
                                  ret, nj_es_armed));
    } else {
        /* The burst header the kernel just copied (IEC 61937 Pa Pb Pc Pd + the first payload
         * bytes): LG's own, or the chunk nj_es_swap pointed the write at. */
        const unsigned char *b = (const unsigned char *)(unsigned long)w[0];
        char head[3 * 16 + 1] = "-";
        if (b && w[2] >= 16)
            for (int k = 0; k < 16; k++)
                snprintf(head + 3 * k, 4, "%02x ", b[k]);
        trace_line(line, snprintf(line, sizeof line,
                                  "ioctl R fd=%d req=0x%08lx n=%u ret=%d armed=%d w=%08x %08x %08x %08x %08x %08x %08x %08x %08x %08x head=%s\n",
                                  fd, req, count, ret, nj_es_armed, w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7],
                                  w[8], w[9], head));
    }
}

/* Called by es_carrier::trace_stop: one line per (fd, request) with its count. */
void nj_es_trace_dump(void) {
    char line[160];
    while (__sync_lock_test_and_set(&trace_lock, 1))
        ;
    for (int i = 0; i < TRACE_SLOTS && trace_slot[i].count; i++)
        trace_line(line, snprintf(line, sizeof line, "ioctl total fd=%d req=0x%08lx count=%u errors=%u\n",
                                  trace_slot[i].fd, trace_slot[i].req, trace_slot[i].count, trace_slot[i].errors));
    trace_line(line, snprintf(line, sizeof line, "ioctl total overflow=%u r_overflow=%u\n", trace_overflow, trace_r_overflow));
    memset(trace_slot, 0, sizeof trace_slot);
    trace_overflow = 0;
    trace_r_overflow = 0;
    __sync_lock_release(&trace_lock);
}

int ioctl(int fd, unsigned long req, ...) {
    va_list ap;
    va_start(ap, req);
    void *arg = va_arg(ap, void *);
    va_end(ap);
    unsigned *w = arg;
    int es = nj_es_armed && req == 0x40285207UL && w && w[8] == 1;
    if (es)
        nj_es_swap(w);
    int ret = (int)syscall(SYS_ioctl, fd, req, arg);
    /* Traced before nj_es_swap_done puts liblxa's words back, so a swapped write logs the burst
     * the kernel actually copied (our queued chunk), not LG's silent E-AC-3. */
    if (nj_es_trace_fd >= 0)
        trace(fd, req, ((req >> 30) & 1) && ((req >> 16) & 0x3fff) >= 40 ? w : 0, ret);
    if (es)
        nj_es_swap_done(w, ret);
    return ret;
}
