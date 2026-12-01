/* Pure helpers shared by tools.c and its native tests. No CRT dependency. */
#ifndef LIGHTVM_GUEST_UTIL_H
#define LIGHTVM_GUEST_UTIL_H
#include <windows.h>
#include <stdint.h>

/* The host listing carries no times; WebDAV redirectors still require a
   well-formed date. 2001-01-01T00:00:00Z is reported for every entry. */
#define DAV_FIXED_TIME 978307200ULL
#define TRANSFER_IDLE_MS 120000UL
#define MAP_PERIOD_MS 30000UL
#define MAP_FIRST_LETTER L'Z'
#define MAP_LAST_LETTER L'G'

static void util_digits(char *out,unsigned value,unsigned width){while(width--){out[width]=(char)('0'+value%10);value/=10;}}
/* Days since 1970-01-01 to a proleptic Gregorian civil date (H. Hinnant). */
static void util_civil(uint64_t days,unsigned *year,unsigned *month,unsigned *day){
    uint64_t z=days+719468,era=z/146097,doe=z-era*146097,yoe=(doe-doe/1460+doe/36524-doe/146096)/365,doy=doe-(365*yoe+yoe/4-yoe/100),mp=(5*doy+2)/153;
    *day=(unsigned)(doy-(153*mp+2)/5+1);*month=(unsigned)(mp<10?mp+3:mp-9);*year=(unsigned)(yoe+era*400+(*month<=2));
}
/* RFC 1123, e.g. "Mon, 01 Jan 2001 00:00:00 GMT"; out holds 30 bytes. */
static void http_date(uint64_t seconds,char *out){
    static const char days[]="ThuFriSatSunMonTueWed",months[]="JanFebMarAprMayJunJulAugSepOctNovDec";
    uint64_t day_count=seconds/86400;unsigned rest=(unsigned)(seconds%86400),year,month,day,i;
    if(seconds>253402300799ULL){seconds=DAV_FIXED_TIME;day_count=seconds/86400;rest=(unsigned)(seconds%86400);}
    util_civil(day_count,&year,&month,&day);
    for(i=0;i<3;++i){out[i]=days[(day_count%7)*3+i];out[8+i]=months[(month-1)*3+i];}
    out[3]=',';out[4]=' ';util_digits(out+5,day,2);out[7]=' ';out[11]=' ';util_digits(out+12,year,4);out[16]=' ';
    util_digits(out+17,rest/3600,2);out[19]=':';util_digits(out+20,rest/60%60,2);out[22]=':';util_digits(out+23,rest%60,2);
    out[25]=' ';out[26]='G';out[27]='M';out[28]='T';out[29]=0;
}
/* RFC 3339 for creationdate, e.g. "2001-01-01T00:00:00Z"; out holds 21 bytes. */
static void iso_date(uint64_t seconds,char *out){
    unsigned year,month,day,rest;
    if(seconds>253402300799ULL)seconds=DAV_FIXED_TIME;
    rest=(unsigned)(seconds%86400);util_civil(seconds/86400,&year,&month,&day);
    util_digits(out,year,4);out[4]='-';util_digits(out+5,month,2);out[7]='-';util_digits(out+8,day,2);out[10]='T';
    util_digits(out+11,rest/3600,2);out[13]=':';util_digits(out+14,rest/60%60,2);out[16]=':';util_digits(out+17,rest%60,2);out[19]='Z';out[20]=0;
}

/* GetTickCount wraps every 49.7 days; unsigned subtraction stays correct. */
static int transfer_expired(DWORD now,DWORD last,DWORD idle){return (DWORD)(now-last)>idle;}

/* A file-channel request is retried once, on a fresh connection, only when
   the failed connection was reused (a fresh one already failed), the reply
   did not time out, and either no reply byte arrived or the op is read-only. */
static int file_retry_allowed(int reused,int reply_started,int timed_out,int read_only){
    return reused&&!timed_out&&(!reply_started||read_only);
}

static WCHAR util_lower(WCHAR c){return c>=L'A'&&c<=L'Z'?(WCHAR)(c+32):c;}
static int util_wequal(const WCHAR *a,const WCHAR *b){while(*a&&util_lower(*a)==util_lower(*b)){++a;++b;}return util_lower(*a)==util_lower(*b);}
/* expected is \\localhost@47081\DavWWWRoot\<name>. Some redirectors report
   the connection without the DavWWWRoot segment. */
static int dav_remote_matches(const WCHAR *reported,const WCHAR *expected){
    static const WCHAR root[]=L"DavWWWRoot\\";WCHAR shortened[260];unsigned i=0,j=0,k;
    if(util_wequal(reported,expected))return 1;
    while(expected[i]&&j<259){
        for(k=0;root[k]&&expected[i+k]&&util_lower(expected[i+k])==util_lower(root[k]);++k);
        if(!root[k]&&i&&expected[i-1]==L'\\'){i+=k;continue;}
        shortened[j++]=expected[i++];
    }
    shortened[j]=0;return !expected[i]&&util_wequal(reported,shortened);
}
/* Letters are assigned from Z: downward and never below G:. A letter used by
   the system or by another share of ours is skipped. Returns 0 if none. */
static WCHAR map_free_letter(DWORD drives,const WCHAR *taken,unsigned count){
    WCHAR letter;unsigned i;
    for(letter=MAP_FIRST_LETTER;letter>=MAP_LAST_LETTER;--letter){
        int used=(drives&(1UL<<(letter-L'A')))!=0;
        for(i=0;i<count&&!used;++i)if(taken[i]==letter)used=1;
        if(!used)return letter;
    }
    return 0;
}
/* Staging file of an upload in progress: ".lightvm-transfer-" plus the
   transfer id. Only Tools creates them; one left at start-up is orphaned. */
static int stage_name(const WCHAR *name){
    static const WCHAR prefix[]=L".lightvm-transfer-";unsigned i;
    for(i=0;prefix[i];++i)if(name[i]!=prefix[i])return 0;
    return name[i]!=0;
}
#endif
