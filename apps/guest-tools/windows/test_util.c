/* Native tests for guest_util.h; compile alone and run on a Windows host. */
#include <stdio.h>
#include <string.h>
#include <assert.h>
#include "guest_util.h"
int main(void){
    char date[30],iso[21];WCHAR taken[4]={0,0,0,0};TypeEvent ev[16];static TypeEvent big[TYPE_MAX_EVENTS];static WCHAR many[TYPE_MAX_UNITS+1];unsigned i;
    /* RFC 1123 and RFC 3339 formatting, including weekdays and leap days. */
    http_date(DAV_FIXED_TIME,date);assert(strcmp(date,"Mon, 01 Jan 2001 00:00:00 GMT")==0);
    iso_date(DAV_FIXED_TIME,iso);assert(strcmp(iso,"2001-01-01T00:00:00Z")==0);
    http_date(0,date);assert(strcmp(date,"Thu, 01 Jan 1970 00:00:00 GMT")==0);
    http_date(951782400ULL+86399,date);assert(strcmp(date,"Tue, 29 Feb 2000 23:59:59 GMT")==0);
    http_date(1798761599ULL,date);assert(strcmp(date,"Thu, 31 Dec 2026 23:59:59 GMT")==0);
    iso_date(1798761599ULL,iso);assert(strcmp(iso,"2026-12-31T23:59:59Z")==0);
    http_date(~0ULL,date);assert(strcmp(date,"Mon, 01 Jan 2001 00:00:00 GMT")==0);
    /* Idle slot reaping across the GetTickCount wrap. */
    assert(!transfer_expired(1000,1000,TRANSFER_IDLE_MS));
    assert(!transfer_expired(121000,1000,TRANSFER_IDLE_MS));
    assert(transfer_expired(121001,1000,TRANSFER_IDLE_MS));
    assert(!transfer_expired(100,0xFFFFFF00UL,TRANSFER_IDLE_MS));
    assert(transfer_expired(200000,0xFFFFFF00UL,TRANSFER_IDLE_MS));
    /* Replay decision: only on a reused connection, never after a timeout,
       and after a partial reply only for read-only requests. */
    assert(file_retry_allowed(1,0,0,0));
    assert(file_retry_allowed(1,1,0,1));
    assert(!file_retry_allowed(1,1,0,0));
    assert(!file_retry_allowed(0,0,0,1));
    assert(!file_retry_allowed(1,0,1,1));
    /* Reported mapping names. */
    assert(dav_remote_matches(L"\\\\LOCALHOST@47081\\davwwwroot\\Builds",L"\\\\localhost@47081\\DavWWWRoot\\Builds"));
    assert(dav_remote_matches(L"\\\\localhost@47081\\Builds",L"\\\\localhost@47081\\DavWWWRoot\\Builds"));
    assert(!dav_remote_matches(L"\\\\localhost@47081\\DavWWWRoot\\Other",L"\\\\localhost@47081\\DavWWWRoot\\Builds"));
    assert(!dav_remote_matches(L"\\\\server\\Builds",L"\\\\localhost@47081\\DavWWWRoot\\Builds"));
    assert(!dav_remote_matches(L"\\\\localhost@47081\\DavWWWRoot\\Build",L"\\\\localhost@47081\\DavWWWRoot\\Builds"));
    /* Letters: Z: downward, skipping used and already assigned, never below G:. */
    assert(map_free_letter(0,taken,4)==L'Z');
    assert(map_free_letter(1UL<<('Z'-'A'),taken,4)==L'Y');
    taken[0]=L'Z';taken[1]=L'X';assert(map_free_letter(1UL<<('Y'-'A'),taken,4)==L'W');
    assert(map_free_letter(0x03FFFFC0UL,taken,4)==0);
    assert(map_free_letter(0x03FFFF80UL,taken,4)==L'G');
    /* Orphaned staging names. */
    assert(stage_name(L".lightvm-transfer-0a1b"));
    assert(!stage_name(L".lightvm-transfer-"));
    assert(!stage_name(L".lightvm-transfe"));
    assert(!stage_name(L"lightvm-transfer-0a1b"));
    assert(!stage_name(L"report.txt"));
    /* Unicode typing plan: press and release per unit, Enter and Tab as keys. */
    assert(type_events(L"a",1,ev,16)==2);
    assert(ev[0].unit==L'a'&&ev[0].vk==0&&ev[0].flags==KEYEVENTF_UNICODE);
    assert(ev[1].unit==L'a'&&ev[1].flags==(KEYEVENTF_UNICODE|KEYEVENTF_KEYUP));
    assert(type_events(L"\x00e8",1,ev,16)==2&&ev[0].unit==0x00E8);
    assert(type_events(L"x\r\ny\rz\n\t",8,ev,16)==14);
    assert(ev[2].vk==VK_RETURN&&ev[2].unit==0&&ev[2].flags==0&&ev[3].flags==KEYEVENTF_KEYUP);
    assert(ev[4].unit==L'y'&&ev[6].vk==VK_RETURN&&ev[8].unit==L'z'&&ev[10].vk==VK_RETURN&&ev[12].vk==VK_TAB);
    /* U+1F600 as a surrogate pair: both units, in order. */
    assert(type_events(L"\xD83D\xDE00",2,ev,16)==4);
    assert(ev[0].unit==0xD83D&&ev[2].unit==0xDE00&&ev[1].flags==(KEYEVENTF_UNICODE|KEYEVENTF_KEYUP));
    /* Refused: empty, lone surrogates, other control characters, capacity. */
    assert(type_events(L"",0,ev,16)==0);
    assert(type_events(L"\xD83D",1,ev,16)==0);
    assert(type_events(L"\xD83Dx",2,ev,16)==0);
    assert(type_events(L"\xDE00",1,ev,16)==0);
    assert(type_events(L"a\x1b",2,ev,16)==0);
    assert(type_events(L"a\x0085",2,ev,16)==0);
    assert(type_events(L"abc",3,ev,4)==0);
    for(i=0;i<TYPE_MAX_UNITS;++i)many[i]=L'q';
    assert(type_events(many,TYPE_MAX_UNITS,big,TYPE_MAX_EVENTS)==TYPE_MAX_EVENTS);
    assert(type_events(many,TYPE_MAX_UNITS+1,big,TYPE_MAX_EVENTS)==0);
    /* Clock conversions and threshold. */
    assert(clock_unix_ms(116444736000000000ULL)==0);
    assert(clock_filetime(0)==116444736000000000ULL);
    assert(clock_unix_ms(clock_filetime(1798761599123LL))==1798761599123LL);
    assert(clock_plausible(1798761599123LL)&&!clock_plausible(0)&&!clock_plausible(CLOCK_MAX_MS+1));
    assert(!clock_needs_set(0,2000)&&!clock_needs_set(2000,2000)&&!clock_needs_set(-2000,2000));
    assert(clock_needs_set(2001,2000)&&clock_needs_set(-2001,2000)&&clock_needs_set(-90000000,2000));
    puts("Guest helpers: PASS");return 0;
}
