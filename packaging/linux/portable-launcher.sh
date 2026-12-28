#!/bin/sh
set -eu

if [ -n "${APPDIR:-}" ]; then
    app_prefix="$APPDIR/usr"
    if [ -d "$APPDIR/usr/lib" ]; then
        export LD_LIBRARY_PATH="$APPDIR/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    fi
else
    app_prefix="/app"
fi

# Portable formats cannot register a system-wide GNOME extension at install
# time. Keep the bundled companion in the host per-user extension directory so
# the application still has its tray-side integration after GNOME reloads it.
# Inside Flatpak, XDG_DATA_HOME points into ~/.var/app/... which host GNOME
# Shell does not scan, so always target $HOME/.local/share there.
(
    extension_uuid="agents-usage@local"
    extension_source="$app_prefix/share/gnome-shell/extensions/$extension_uuid"
    if [ -n "${FLATPAK_ID:-}" ] || [ -f "/.flatpak-info" ]; then
        data_home="$HOME/.local/share"
    else
        data_home="${XDG_DATA_HOME:-$HOME/.local/share}"
    fi
    extension_target="$data_home/gnome-shell/extensions/$extension_uuid"
    if [ -d "$extension_source" ]; then
        source_version="$(sed -n 's/.*"version"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$extension_source/metadata.json" | head -n 1)"
        target_version=""
        if [ -f "$extension_target/metadata.json" ]; then
            target_version="$(sed -n 's/.*"version"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$extension_target/metadata.json" | head -n 1)"
        fi
        if [ "$source_version" != "$target_version" ]; then
            mkdir -p "$(dirname "$extension_target")"
            extension_stage="$(dirname "$extension_target")/.${extension_uuid}.stage-$$"
            extension_previous="$(dirname "$extension_target")/.${extension_uuid}.previous-$$"
            rm -rf "$extension_stage" "$extension_previous"
            cp -R "$extension_source" "$extension_stage"
            if [ -d "$extension_target" ]; then mv "$extension_target" "$extension_previous"; fi
            mv "$extension_stage" "$extension_target"
            rm -rf "$extension_previous"
        fi
    fi
) || true

exec "$app_prefix/libexec/agents-usage" "$@"
