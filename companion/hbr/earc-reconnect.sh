# earc-reconnect.sh: make LG reconnect its eARC output on an LG CX (local Native Jelly build, not
# upstream). Sound Out -> TV speaker -> HDMI eARC, restored in the same run.
#
# Runs as root: Native Jelly sends it through Homebrew Channel's exec (player/earc_reconnect.rs)
# with NJ_REASON first-play, lease-moved, reload, reassert, leave-hbr or restore, and plain POSIX sh is enough (no
# bash features; `shellcheck -s sh` clean). Prints one "reconnect: <result>" line.
#
# - State (lock, per-reason stamps, the "moved" marker, the log) lives in a root-owned 0700
#   directory that is refused when it is a symlink or not owned by this uid; file contents are
#   validated as numbers before any arithmetic.
# - The lock holds "<pid> <uptime>": a lock whose process is gone or older than 60 s is stale and
#   taken over, so a killed run never blocks later ones.
# - Once the output has left external_arc, the "moved" marker exists until it is back; an exit
#   from any point (error, INT/TERM/HUP) makes one last attempt to put external_arc back, and
#   NJ_REASON=restore puts it back later if a run was killed (only while the marker exists, so the
#   owner's own choice of TV speaker is never overridden).
# - At most one toggle per reason per 20 s; nothing unless the output is external_arc; bounded to
#   about 25 s (Homebrew Channel's exec gives the app 60 s). Off switch:
#   /media/developer/earc_route.noreconnect.
why=${NJ_REASON:-manual}
case $why in first-play|lease-moved|reload|reassert|leave-hbr|restore|manual) ;; *) why=manual ;; esac
OFF=/media/developer/earc_route.noreconnect
DIR=
locked=0
safe=

uptime_s() {
    u=$(cut -d' ' -f1 /proc/uptime 2>/dev/null)
    u=${u%%.*}
    case $u in '' | *[!0-9]*) u=0 ;; esac
    echo "$u"
}
START=$(uptime_s)
DEADLINE=$((START + 25))

say() {
    echo "reconnect: $*"
    if [ -n "$safe" ] && [ ! -L "$DIR/log" ]; then
        echo "$(date '+%F %T') up=$(uptime_s) [$why] $*" >>"$DIR/log"
    fi
}

# A directory only this uid can write: not a symlink, mode 0700, owned by this uid.
private_dir() {
    [ -L "$1" ] && return 1
    [ -d "$1" ] || mkdir -m 700 "$1" 2>/dev/null || return 1
    [ -L "$1" ] && return 1
    # shellcheck disable=SC2046 # word splitting of ls's columns is the point
    set -- $(ls -ldn "$1" 2>/dev/null)
    case $1 in drwx------ | drwx------[.+@]) ;; *) return 1 ;; esac
    [ "$3" = "$(id -u)" ]
}

# A number read from a state file, or empty.
number() {
    [ -L "$1" ] && return 0
    n=$(cat "$1" 2>/dev/null)
    case $n in '' | *[!0-9]*) n= ;; esac
    echo "$n"
}

out() {
    luna-send -n 1 -w 2000 luna://com.webos.service.audio/getSoundOutput '{}' 2>/dev/null |
        sed -n 's/.*"soundOutput" *: *"\([a-z_]*\)".*/\1/p'
}

# Wait until the output reads $1, until $2 (uptime).
wait_out() {
    while [ "$(out)" != "$1" ]; do
        [ "$(uptime_s)" -lt "$2" ] || return 1
        sleep 1
    done
}

# Switch the output to $1 and wait for it, giving up at $2 (uptime).
to() {
    luna-send -n 1 -w 2000 luna://com.webos.service.apiadapter/audio/changeSoundOutput "{\"output\":\"$1\"}" >/dev/null 2>&1
    end=$(($(uptime_s) + 4))
    [ "$end" -le "$2" ] || end=$2
    wait_out "$1" "$end" && return 0
    [ "$(uptime_s)" -lt "$2" ] || return 1
    luna-send -n 1 -w 2000 luna://com.webos.settingsservice/setSystemSettings \
        "{\"category\":\"sound\",\"settings\":{\"soundOutput\":\"$1\"}}" >/dev/null 2>&1
    wait_out "$1" "$2"
}

# The lock: mkdir, then "<pid> <uptime>"; a dead or old owner's lock is taken over.
take_lock() {
    if ! mkdir "$DIR/lock" 2>/dev/null; then
        [ -L "$DIR/lock" ] && return 1
        owner=$(cat "$DIR/lock/owner" 2>/dev/null)
        pid=${owner%% *} at=${owner#* }
        case $pid in '' | *[!0-9]*) pid=0 ;; esac
        case $at in '' | *[!0-9]*) at=0 ;; esac
        if [ "$pid" -gt 0 ] && kill -0 "$pid" 2>/dev/null && [ "$at" -le "$START" ] && [ $((START - at)) -lt 60 ]; then
            return 1
        fi
        say "stale lock (pid $pid, up=$at) taken over"
        rm -rf "$DIR/lock"
        mkdir "$DIR/lock" 2>/dev/null || return 1
    fi
    echo "$$ $START" >"$DIR/lock/owner"
    locked=1
}

finish() {
    if [ "$locked" = 1 ] && [ -e "$DIR/moved" ]; then
        if to external_arc $((DEADLINE + 8)); then
            rm -f "$DIR/moved"
            say "restored external_arc on exit"
        else
            say "FAILED: output left at '$(out)' on exit"
        fi
    fi
    [ "$locked" = 1 ] && rm -rf "$DIR/lock"
}

[ -e "$OFF" ] && { say "skip: off switch"; exit 0; }
for d in /var/run/earc-reconnect /media/developer/.earc-reconnect; do
    if private_dir "$d"; then
        DIR=$d safe=1
        break
    fi
done
[ -n "$safe" ] || { say "skip: no private state directory"; exit 0; }
take_lock || { say "skip: another reconnect is running"; exit 0; }
trap finish EXIT
trap 'exit 1' INT TERM HUP

if [ "$why" = restore ]; then
    [ -e "$DIR/moved" ] || { say "restore: no toggle left the output"; exit 0; }
    cur=$(out)
    case $cur in
    external_arc)
        rm -f "$DIR/moved"
        say "restore: already external_arc"
        ;;
    tv_speaker)
        if to external_arc "$DEADLINE"; then
            rm -f "$DIR/moved"
            say "restored: tv_speaker -> external_arc"
        else
            say "FAILED: restore left the output at '$(out)'"
            exit 1
        fi
        ;;
    *)
        rm -f "$DIR/moved"
        say "restore: output is '${cur:-unknown}'; left alone"
        ;;
    esac
    exit 0
fi

last=$(number "$DIR/last-$why")
if [ -n "$last" ] && [ "$last" -le "$START" ] && [ $((START - last)) -lt 20 ]; then
    say "skip: the last $why reconnect was $((START - last)) s ago"
    exit 0
fi
cur=$(out)
[ "$cur" = external_arc ] || { say "skip: sound output is '${cur:-unknown}', not external_arc"; exit 0; }
[ -L "$DIR/last-$why" ] || echo "$START" >"$DIR/last-$why"
: >"$DIR/moved"
moved=1
to tv_speaker "$DEADLINE" || { moved=0; say "warn: TV speaker not reached (output '$(out)')"; }
sleep 1
to external_arc "$DEADLINE" || { say "FAILED: sound output left at '$(out)'"; exit 1; }
rm -f "$DIR/moved"
[ $moved = 1 ] || { say "FAILED: LG did not leave external_arc; nothing reconnected"; exit 1; }
say "done: tv_speaker -> external_arc"
