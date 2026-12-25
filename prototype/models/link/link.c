// A link between two network namespaces, in user space: delays every packet and limits the rate, like netem.
// usage: link <rtt ms> <down kbit/s, 0 = no limit> <up kbit/s> <loss %> -- <server command> -- <client command>
// The server runs in a namespace of its own with the address 10.9.0.2; the client reaches it from 10.8.0.2.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/if.h>
#include <linux/if_tun.h>
#include <linux/route.h>
#include <poll.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/wait.h>
#include <sys/socket.h>
#include <signal.h>
#include <time.h>
#include <unistd.h>
static void die(const char *w) { perror(w); exit(1); }
static long long now(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1000000000LL + t.tv_nsec; }
static void set_addr(struct sockaddr *a, const char *ip) { struct sockaddr_in *s = (void *)a; memset(s, 0, sizeof *s); s->sin_family = AF_INET; inet_pton(AF_INET, ip, &s->sin_addr); }
static int tun(const char *name, const char *ip, const char *peer) {
  int fd = open("/dev/net/tun", O_RDWR | O_NONBLOCK); if (fd < 0) die("tun");
  struct ifreq r = {0}; strcpy(r.ifr_name, name); r.ifr_flags = IFF_TUN | IFF_NO_PI; if (ioctl(fd, TUNSETIFF, &r)) die("TUNSETIFF");
  int s = socket(AF_INET, SOCK_DGRAM, 0);
  memset(&r, 0, sizeof r); strcpy(r.ifr_name, name); set_addr(&r.ifr_addr, ip); if (ioctl(s, SIOCSIFADDR, &r)) die("addr");
  set_addr(&r.ifr_dstaddr, peer); if (ioctl(s, SIOCSIFDSTADDR, &r)) die("dst");
  r.ifr_mtu = 1500; if (ioctl(s, SIOCSIFMTU, &r)) die("mtu");
  r.ifr_qlen = 10000; ioctl(s, SIOCSIFTXQLEN, &r);
  r.ifr_flags = IFF_UP | IFF_RUNNING; if (ioctl(s, SIOCSIFFLAGS, &r)) die("up");
  memset(&r, 0, sizeof r); strcpy(r.ifr_name, "lo"); r.ifr_flags = IFF_UP; ioctl(s, SIOCSIFFLAGS, &r);
  close(s); return fd;
}
typedef struct { long long at; int len; unsigned char data[1600]; } Packet;
#define N 65536
typedef struct { Packet *ring; unsigned head, tail; long long busy_until, delay; double ns_per_byte; int from, to; } Way;
static double loss;
static int take(Way *w) { // read all packets that are there
  int any = 0;
  while (w->head - w->tail < N) {
    Packet *p = &w->ring[w->head % N]; p->len = read(w->from, p->data, sizeof p->data);
    if (p->len <= 0) break;
    any = 1; if (loss > 0 && drand48() * 100 < loss) continue;
    long long t = now(); if (w->busy_until < t) w->busy_until = t;
    w->busy_until += (long long)(p->len * w->ns_per_byte); p->at = w->busy_until + w->delay; w->head++;
  }
  return any;
}
static long long give(Way *w) { // when the next one is due
  while (w->tail != w->head) { Packet *p = &w->ring[w->tail % N]; if (p->at > now()) return p->at; if (write(w->to, p->data, p->len) < 0 && errno != EAGAIN) {} w->tail++; }
  return -1;
}
int main(int c, char **v) {
  double rtt = atof(v[1]), down = atof(v[2]), up = atof(v[3]); loss = atof(v[4]);
  int a = 6; char **server = &v[a]; while (a < c && strcmp(v[a], "--")) a++; v[a] = 0; char **client = &v[a + 1];
  int there = 0; int home = open("/proc/self/ns/net", O_RDONLY);
  if (unshare(CLONE_NEWNET)) die("unshare"); int remote = open("/proc/self/ns/net", O_RDONLY);
  there = tun("tunb", "10.9.0.2", "10.8.0.2");
  pid_t sp = fork(); if (!sp) { setpgid(0, 0); execvp(server[0], server); die(server[0]); }
  if (setns(home, CLONE_NEWNET)) die("setns"); if (unshare(CLONE_NEWNET)) die("unshare");
  int here = tun("tuna", "10.8.0.2", "10.9.0.2"); (void)remote;
  usleep(300000);
  pid_t cp = fork(); if (!cp) { execvp(client[0], client); die(client[0]); }
  Way ways[2] = {{calloc(N, sizeof(Packet)), 0, 0, 0, (long long)(rtt * 5e5), up > 0 ? 8e6 / up : 0, here, there},
                 {calloc(N, sizeof(Packet)), 0, 0, 0, (long long)(rtt * 5e5), down > 0 ? 8e6 / down : 0, there, here}};
  for (;;) {
    take(&ways[0]); take(&ways[1]); long long x = give(&ways[0]), y = give(&ways[1]);
    long long next = x < 0 ? y : y < 0 ? x : x < y ? x : y; int status; if (waitpid(cp, &status, WNOHANG) == cp) { kill(-sp, SIGTERM); kill(sp, SIGTERM); return WEXITSTATUS(status); }
    struct pollfd f[2] = {{here, POLLIN, 0}, {there, POLLIN, 0}}; long long wait = next < 0 ? 20000000 : next - now(); if (wait > 20000000) wait = 20000000; if (wait < 0) wait = 0;
    struct timespec t = {0, wait}; ppoll(f, 2, &t, 0);
  }
}
