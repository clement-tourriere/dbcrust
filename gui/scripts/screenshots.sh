#!/usr/bin/env bash
# Render the desktop app's README/docs screenshots headlessly.
#   mise run gui:screenshots                          every image
#   mise run gui:screenshots -- query explain         only these scenes (or image names)
#   mise run gui:screenshots -- home --scale 1        flags after the names go to every render
#
# Each image is a headless scene of the app (`dbcrust-gui --list-scenes`)
# rendered with demo data: a headless run points DBCRUST_CONFIG_DIR at an
# empty temporary directory, so no session, recent entry or secret of yours
# shows up. No window and no database are needed, but rendering needs a
# Vulkan driver (Metal on macOS): on a Linux machine without a GPU, install
# Mesa's lavapipe (`mesa-vulkan-drivers`) and export
# VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json.
set -euo pipefail

cd "$(dirname "$0")/../.."

out=docs/public/screenshots
bin="${CARGO_TARGET_DIR:-gui/target}/gui-release/dbcrust-gui"

# image (docs/public/screenshots/<image>.png), scene, theme
shots=(
    "gui-home home dark"
    "gui-home-new home-new dark"
    "gui-home-docker-failed home-docker-failed dark"
    "gui-query query dark"
    "gui-query-light query light"
    "gui-explorer explorer dark"
    "gui-explain explain dark"
    "gui-inspector inspector dark"
    "gui-palette palette dark"
    "gui-saved-call saved-call dark"
    "gui-settings settings dark"
)

# Leading words pick images (by scene, `gui-query-light` or `query-light`);
# everything from the first flag on is passed to each render.
names=()
while [ "$#" -gt 0 ] && [[ "$1" != -* ]]; do
    names+=("$1")
    shift
done

selected() { # image scene
    [ "${#names[@]}" -eq 0 ] && return 0
    local name
    for name in "${names[@]}"; do
        if [ "$name" = "$2" ] || [ "$name" = "$1" ] || [ "gui-$name" = "$1" ]; then
            return 0
        fi
    done
    return 1
}

for name in ${names[@]+"${names[@]}"}; do
    found=0
    for shot in "${shots[@]}"; do
        read -r image scene _ <<<"$shot"
        if [ "$name" = "$scene" ] || [ "$name" = "$image" ] || [ "gui-$name" = "$image" ]; then
            found=1
        fi
    done
    if [ "$found" -eq 0 ]; then
        echo "No screenshot named “$name”. Images:" >&2
        for shot in "${shots[@]}"; do
            read -r image scene theme <<<"$shot"
            echo "  $image  (scene $scene, $theme)" >&2
        done
        exit 2
    fi
done

# A mise task already runs cargo through the mbx wrapper (mise.toml); run
# directly, go through mise anyway so the build hits the shared cache.
if [ -n "${MISE_TASK_NAME:-}" ]; then
    cargo=(cargo)
elif command -v mise >/dev/null 2>&1; then
    cargo=(mise exec -- cargo)
else
    cargo=(./bin/mise exec -- cargo)
fi
"${cargo[@]}" build --manifest-path gui/Cargo.toml -p dbcrust-gui --profile gui-release --features tooling

mkdir -p "$out"
for shot in "${shots[@]}"; do
    read -r image scene theme <<<"$shot"
    selected "$image" "$scene" || continue
    echo "$out/$image.png  (scene $scene, $theme)"
    "$bin" --snap "$out/$image.png" --scene "$scene" --size 1440x900 --theme "$theme" --scale 2 \
        ${@+"$@"}
done
