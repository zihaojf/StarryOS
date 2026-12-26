#define _GNU_SOURCE
#include <errno.h>
#include <assert.h>
#include <stdint.h>
#include <time.h>
#include <unistd.h>
#include <signal.h>
#include <sched.h>
#include <stdio.h>
#include <fcntl.h>
#include <sys/time.h>
#include <sys/syscall.h>
static volatile sig_atomic_t hit;
static void alarmed(int signum) { (void)signum; hit++; }
static int64_t ns(void) {struct timespec t;assert(clock_gettime(1,&t)==0);return t.tv_sec*1000000000LL+t.tv_nsec;}
static struct timespec ts(int64_t n){return (struct timespec){n/1000000000,n%1000000000};}
int main(void){
 int fd=open("/dev/cpu_dma_latency", O_RDWR);assert(fd>=0);int32_t bound=0;
 assert(write(fd,&bound,4)==4);struct sched_param p={.sched_priority=60};
 assert(syscall(SYS_sched_setscheduler,0,SCHED_FIFO,&p)==0);
 int64_t small=INT64_MAX,large=0;
 for(int i=0;i<96;i++){
  int64_t delay=(int64_t[]){13000,23900,24000,25500,50000,250000,1290000,6000000}[i%8];
  int64_t target=ns()+delay;
  struct timespec t=ts(target);
  assert(!clock_nanosleep(CLOCK_MONOTONIC,TIMER_ABSTIME,&t,NULL));
  int64_t late=ns()-target;
  assert(late>=0);if(late<small)small=late;if(late>large)large=late;
  int64_t start=ns();t=ts(delay);
  assert(!nanosleep(&t,NULL));assert(ns()-start>=delay);
 }
 printf("192 deadline checks passed min=%ld max=%ld ns\n",(long)small,(long)large);
 struct sigaction a={.sa_handler=alarmed};sigemptyset(&a.sa_mask);assert(!sigaction(SIGALRM,&a,NULL));
 for(int absolute=0;absolute<=1;absolute++){
  struct itimerval timer={.it_value.tv_usec=1000};
  assert(!setitimer(ITIMER_REAL,&timer,NULL));
  struct timespec req=ts((absolute?ns():0)+25000000), rem=ts(0);
  int result=clock_nanosleep(1,absolute?TIMER_ABSTIME:0,&req,&rem);
  assert(result==EINTR && hit==1+absolute);
  if(!absolute)assert(rem.tv_sec==0 && rem.tv_nsec>0 && rem.tv_nsec<25000000);
 }
 close(fd);puts("RT signal and deadline OK");
 return 0;
}
