# Make LG reconnect its eARC output: Sound Out -> TV speaker -> HDMI eARC, restored in the same run.
# Runs as root: Native Jelly sends it through Homebrew Channel's exec (player/earc_reconnect.rs) with
# NJ_REASON first-play, lease-moved or leave-hbr. Prints "reconnect: <result>". At most one toggle
# per reason per 20 s (a stop then replay needs the leave-hbr toggle and then the new play's own).
# Off switch: /media/developer/earc_route.noreconnect. Log: /tmp/earc-reconnect.log.
why=${NJ_REASON:-manual}
LOG=/tmp/earc-reconnect.log
say() { echo "reconnect: $*"; echo "$(date '+%F %T') up=$(cut -d' ' -f1 /proc/uptime) [$why] $*" >>"$LOG"; }
out() {
    luna-send -n 1 -w 4000 luna://com.webos.service.audio/getSoundOutput '{}' 2>/dev/null |
        sed -n 's/.*"soundOutput" *: *"\([a-z_]*\)".*/\1/p'
}
wait_out() { n=0; while [ "$(out)" != "$1" ] && [ $n -lt 4 ]; do sleep 1; n=$((n + 1)); done; [ "$(out)" = "$1" ]; }
to() {
    luna-send -n 1 -w 4000 luna://com.webos.service.apiadapter/audio/changeSoundOutput "{\"output\":\"$1\"}" >/dev/null 2>&1
    wait_out "$1" && return 0
    luna-send -n 1 -w 4000 luna://com.webos.settingsservice/setSystemSettings \
        "{\"category\":\"sound\",\"settings\":{\"soundOutput\":\"$1\"}}" >/dev/null 2>&1
    wait_out "$1"
}
[ -e /media/developer/earc_route.noreconnect ] && { say "skip: off switch"; exit 0; }
mkdir /tmp/earc-reconnect.lock 2>/dev/null || { say "skip: another reconnect is running"; exit 0; }
trap 'rmdir /tmp/earc-reconnect.lock' EXIT
up=$(cut -d" " -f1 /proc/uptime); up=${up%%.*}; up=${up:-0}
last=$(cat "/tmp/earc-reconnect.last-$why" 2>/dev/null || echo -1000)
[ $((up - last)) -ge 20 ] || { say "skip: the last $why reconnect was $((up - last)) s ago"; exit 0; }
cur=$(out)
[ "$cur" = external_arc ] || { say "skip: sound output is '${cur:-unknown}', not external_arc"; exit 0; }
echo "$up" >"/tmp/earc-reconnect.last-$why"
moved=1; to tv_speaker || { moved=0; say "warn: TV speaker not reached (output '$(out)')"; }
sleep 1
i=0
until to external_arc; do
    i=$((i + 1))
    [ $i -ge 3 ] && { say "FAILED: sound output left at '$(out)'"; exit 1; }
    sleep 1
done
[ $moved = 1 ] || { say "FAILED: LG did not leave external_arc; nothing reconnected"; exit 1; }
say "done: tv_speaker -> external_arc"
