#!/bin/sh
# nativejelly-hbr.sh: HBR audio support for Native Jelly on a rooted LG TV (earc_route/).
#
#   install APPDIR [KO_SHA256 LOADER_SHA256]
#                    copy the module, its loader and this script to /var/lib/webosbrew/nativejelly-hbr,
#                    hook this script into Homebrew Channel's boot scripts, then run `boot`. With the
#                    two hashes (Native Jelly's download passes them), the root-owned copies must match
#                    them, or nothing is installed
#   boot             load the module (dts_restore_plus's loader checks the kernel first), set its
#                    HBR parameters, and put its lease node in each Native Jelly sandbox
#   refresh          put the lease node in each Native Jelly sandbox again (after installing or
#                    first opening Native Jelly)
#   remove           undo `install`; a module this script loaded stays loaded, switched off, until
#                    the next reboot; on another package's module only the HBR settings are put back
#   status           key=value lines for the companion app's status panel
#
# The module may already be loaded by dts_restore_plus's DTS Enabler, which ships the same module
# with these HBR hooks since 2.86.9. That module is theirs: `boot` only sets its three HBR
# parameters (after saving their values, which `remove` puts back) and never touches `enabled`, the
# switch for their own lease handling.
#
# Runs as root (Homebrew Channel's exec service, or its boot hooks). install, boot, refresh and
# remove end with one result line: `hbr: active`, `hbr: removed` or `hbr: REFUSED: <why>`.
# A root prefix for the tests (ci/test_hbr_installer.py); empty on a television.
R=${NJ_HBR_ROOT:-}
D=$R/var/lib/webosbrew/nativejelly-hbr
HOOK=$R/var/lib/webosbrew/init.d/nativejelly-hbr
P=$R/sys/module/earc_route/parameters
APPS="com.sostk.nativejelly com.sostk.nativejelly.debug"
# Present while the loaded module is the one this script loaded (cleared by a reboot: /var/run).
MINE=$R/var/run/nativejelly-hbr.loaded
# The HBR parameters another package's module had before `boot` set them: "es_out es_ch es_rate".
SAVED=$D/foreign-hbr-params

# The node in every Native Jelly sandbox that exists. A sandbox appears the first time its app runs.
nodes() {
    minor=$(cut -d: -f2 "$R/sys/class/misc/earc_route/dev" 2>/dev/null) || return 1
    [ -n "$minor" ] || return 1
    for app in $APPS; do
        jail="$R/var/palm/jail/$app"
        [ -d "$jail/dev" ] || continue
        rm -f "$jail/dev/earc_route"
        mknod "$jail/dev/earc_route" c 10 "$minor" && chmod 666 "$jail/dev/earc_route"
    done
}

case "$1" in
install)
    [ "$(id -u)" = 0 ] || { echo "hbr: REFUSED: not root (needs a rooted TV with Homebrew Channel)"; exit 1; }
    ls "$2"/hbr/earc_route-4.4*.ko >/dev/null 2>&1 || { echo "hbr: REFUSED: no module in $2/hbr"; exit 1; }
    mkdir -p "$D" "$R/var/lib/webosbrew/init.d" || exit 1
    # earc_route-4.4.ko (C1, webOS 6) and/or earc_route-4.4-cx.ko (CX, webOS 5): the loader picks by ABI + earc_release=.
    cp "$2"/hbr/earc_route-4.4*.ko "$2/hbr/earc-route-load.sh" "$2/hbr/nativejelly-hbr.sh" "$D/" || exit 1
    if [ -n "$3" ]; then
        if [ "$(sha256sum "$D/earc_route-4.4.ko" | cut -d' ' -f1)" != "$3" ] ||
           [ "$(sha256sum "$D/earc-route-load.sh" | cut -d' ' -f1)" != "$4" ]; then
            rm -rf "$D"; echo "hbr: REFUSED: the downloaded module does not match its checksum"; exit 1
        fi
    fi
    printf '#!/bin/sh\nexec sh %s/nativejelly-hbr.sh boot\n' "$D" > "$HOOK" && chmod 755 "$HOOK" || exit 1
    exec sh "$D/nativejelly-hbr.sh" boot
    ;;
boot)
    if [ ! -e "$R/sys/module/earc_route" ]; then
        out=$(sh "$D/earc-route-load.sh" --dts-hd </dev/null 2>&1) || { echo "hbr: REFUSED: $(echo "$out" | tail -n 1)"; exit 1; }
        : > "$MINE"
    fi
    [ -w "$P/es_ch" ] || { echo "hbr: REFUSED: the loaded earc_route has no HBR settings (DTS Enabler before 2.86.9?); update it or reboot without it"; exit 1; }
    if [ ! -e "$MINE" ] && [ ! -e "$SAVED" ]; then
        echo "$(cat "$P/es_out") $(cat "$P/es_ch") $(cat "$P/es_rate")" > "$SAVED" || exit 1
    fi
    echo 8 > "$P/es_ch"; echo 192000 > "$P/es_rate"; echo 1 > "$P/es_out"
    # Mokto's build exposes arc_type; DTS Enabler's fixes it at the tested value and has no such file.
    [ -w "$P/arc_type" ] && echo 6 > "$P/arc_type"
    [ -e "$MINE" ] && echo 1 > "$P/enabled"
    nodes || { echo "hbr: REFUSED: no /dev/earc_route"; exit 1; }
    echo "hbr: active"
    ;;
refresh)
    [ "$(cat "$P/enabled" 2>/dev/null)" = 1 ] && [ "$(cat "$P/es_out" 2>/dev/null)" = 1 ] || { echo "hbr: REFUSED: not active"; exit 1; }
    nodes || { echo "hbr: REFUSED: no /dev/earc_route"; exit 1; }
    echo "hbr: active"
    ;;
remove)
    for app in $APPS; do rm -f "$R/var/palm/jail/$app/dev/earc_route"; done
    if [ -e "$MINE" ]; then
        [ -w "$P/enabled" ] && echo 0 > "$P/enabled"
    elif [ -w "$P/es_out" ]; then
        # Another package's module: put its HBR settings back, defaulting to off.
        set -- $(cat "$SAVED" 2>/dev/null) 0 0 0
        echo "$1" > "$P/es_out"; echo "$2" > "$P/es_ch"; echo "$3" > "$P/es_rate"
    fi
    rm -f "$HOOK" "$MINE"; rm -rf "$D"
    echo "hbr: removed"
    ;;
status)
    echo "root=$([ "$(id -u)" = 0 ] && echo 1 || echo 0)"
    echo "kernel=$(uname -r)"
    echo "installed=$([ -x "$HOOK" ] && echo 1 || echo 0)"
    echo "loaded=$([ -e "$R/sys/module/earc_route" ] && echo 1 || echo 0)"
    echo "ours=$([ -w "$P/es_ch" ] && echo 1 || echo 0)"
    echo "owner=$([ -e "$MINE" ] && echo nativejelly || { [ -e "$R/sys/module/earc_route" ] && echo other || echo none; })"
    echo "enabled=$(cat "$P/enabled" 2>/dev/null || echo 0)"
    echo "hbr=$([ "$(cat "$P/es_out" 2>/dev/null)" = 1 ] && echo 1 || echo 0)"
    for app in $APPS; do
        jail="$R/var/palm/jail/$app"
        if [ -c "$jail/dev/earc_route" ]; then s=node
        elif [ -d "$jail/dev" ]; then s=no-node
        elif [ -d "$R/media/developer/apps/usr/palm/applications/$app" ] || [ -d "$R/media/cryptofs/apps/usr/palm/applications/$app" ]; then s=not-opened
        else s=not-installed; fi
        echo "app.$app=$s"
    done
    ;;
*)
    echo "usage: $0 install APPDIR [KO_SHA256 LOADER_SHA256] | boot | refresh | remove | status"; exit 2
    ;;
esac
