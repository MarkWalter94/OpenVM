/* Reconnect backoff and TCP keep-alive helpers shared by tools.c and its native tests. */
#ifndef LIGHTVM_BACKOFF_H
#define LIGHTVM_BACKOFF_H
#include <winsock2.h>
#ifndef SIO_KEEPALIVE_VALS
#define SIO_KEEPALIVE_VALS _WSAIOW(IOC_VENDOR,4)
#endif
struct keepalive_vals{u_long onoff;u_long keepalivetime;u_long keepaliveinterval;};
#define RECONNECT_MIN_MS 1000UL
#define RECONNECT_MAX_MS 30000UL
/* 0 (connected) -> 1 s, then doubles up to the 30 s cap. */
static DWORD reconnect_delay(DWORD previous){DWORD next=previous<RECONNECT_MIN_MS?RECONNECT_MIN_MS:previous>=RECONNECT_MAX_MS?RECONNECT_MAX_MS:previous*2;return next>RECONNECT_MAX_MS?RECONNECT_MAX_MS:next;}
/* Best effort: probe after 30 s idle, every 5 s; a dead peer then fails recv so the caller reconnects. */
static int socket_keepalive(SOCKET s){
    int yes=1;struct keepalive_vals v;DWORD returned=0;int ok;
    ok=setsockopt(s,SOL_SOCKET,SO_KEEPALIVE,(const char *)&yes,sizeof(yes))==0;
    v.onoff=1;v.keepalivetime=30000;v.keepaliveinterval=5000;
    WSAIoctl(s,SIO_KEEPALIVE_VALS,&v,sizeof(v),NULL,0,&returned,NULL,NULL);
    return ok;
}
#endif
