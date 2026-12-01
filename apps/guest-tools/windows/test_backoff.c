/* Native backoff and keep-alive tests; compile with -lws2_32 and run on a Windows host. */
#include <stdio.h>
#include <assert.h>
#include "backoff.h"
int main(void){
    WSADATA data;SOCKET listener,client,server;struct sockaddr_in address;int length=sizeof(address),enabled=0,optlen=sizeof(enabled);DWORD delay=0,expected[]={1000,2000,4000,8000,16000,30000,30000};unsigned i;
    for(i=0;i<7;++i){delay=reconnect_delay(delay);assert(delay==expected[i]);}
    delay=0;assert(reconnect_delay(delay)==1000);assert(reconnect_delay(500)==1000);assert(reconnect_delay(20000)==30000);assert(reconnect_delay(0xFFFFFFFFUL/2+1)==30000);
    assert(WSAStartup(MAKEWORD(2,2),&data)==0);
    listener=socket(AF_INET,SOCK_STREAM,IPPROTO_TCP);client=socket(AF_INET,SOCK_STREAM,IPPROTO_TCP);assert(listener!=INVALID_SOCKET&&client!=INVALID_SOCKET);
    memset(&address,0,sizeof(address));address.sin_family=AF_INET;address.sin_addr.s_addr=htonl(INADDR_LOOPBACK);
    assert(bind(listener,(struct sockaddr *)&address,sizeof(address))==0&&listen(listener,1)==0&&getsockname(listener,(struct sockaddr *)&address,&length)==0);
    assert(connect(client,(struct sockaddr *)&address,sizeof(address))==0);server=accept(listener,NULL,NULL);assert(server!=INVALID_SOCKET);
    assert(getsockopt(client,SOL_SOCKET,SO_KEEPALIVE,(char *)&enabled,&optlen)==0&&enabled==0);
    assert(socket_keepalive(client));
    optlen=sizeof(enabled);enabled=0;assert(getsockopt(client,SOL_SOCKET,SO_KEEPALIVE,(char *)&enabled,&optlen)==0&&enabled!=0);
    closesocket(server);closesocket(client);closesocket(listener);WSACleanup();
    printf("ok\n");return 0;
}
