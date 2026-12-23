#!/usr/bin/env bash
# Run KiCad ERC/DRC in the pinned KiCad container and render violation reports.
set -u

: "${GITHUB_WORKSPACE:?}" "${RUNNER_TEMP:?}" "${TOOL:?}" "${CHECK:?}" "${INPUT:?}" "${REPORT_NAME:?}"

case "$TOOL" in
  pcb|sch) ;;
  *)
    printf 'Unsupported KiCad tool: %s\n' "$TOOL" >&2
    exit 2
    ;;
esac

KICAD_IMAGE=ghcr.io/kicad/kicad:10.0.5
KICAD10_SYMBOL_DIR=/usr/share/kicad/symbols
report_dir="$RUNNER_TEMP/kicad"
mkdir -p "$report_dir" || exit 2
chmod 777 "$report_dir" || exit 2

docker_kicad() {
  docker run --rm \
    -e HOME=/tmp/kicad-home \
    -e "KICAD10_SYMBOL_DIR=${KICAD10_SYMBOL_DIR}" \
    -v "$GITHUB_WORKSPACE:/workspace:ro" \
    -v "$report_dir:/reports" \
    -w /workspace \
    "$KICAD_IMAGE" \
    kicad-cli "$@"
}

docker_kicad "$TOOL" "$CHECK" \
  --severity-all \
  --output "/reports/${REPORT_NAME}.all.rpt" \
  "/workspace/$INPUT"
full_status=$?

docker_kicad "$TOOL" "$CHECK" \
  --format json \
  --severity-error \
  --exit-code-violations \
  --output "/reports/${REPORT_NAME}.error.json" \
  "/workspace/$INPUT"
error_status=$?

visualization_status=0
if [[ "$TOOL" == "pcb" ]]; then
  docker_kicad pcb export svg \
    --page-size-mode 1 \
    --exclude-drawing-sheet \
    --mode-single \
    --layers "F.Cu,B.Cu,F.Silkscreen,B.Silkscreen,Edge.Cuts" \
    --output "/reports/${REPORT_NAME}.base.svg" \
    "/workspace/$INPUT"
  svg_status=$?

  if [[ "$svg_status" -eq 0 && -s "$report_dir/${REPORT_NAME}.base.svg" && -s "$report_dir/${REPORT_NAME}.error.json" ]]; then
    python3 "$GITHUB_WORKSPACE/.github/scripts/render-kicad-violations.py" \
      --kind pcb \
      --svg "$report_dir/${REPORT_NAME}.base.svg" \
      --report "$report_dir/${REPORT_NAME}.error.json" \
      --text-report "$report_dir/${REPORT_NAME}.all.rpt" \
      --output "$report_dir/${REPORT_NAME}.violations.svg" \
      --summary "$report_dir/${REPORT_NAME}.summary.md" \
      --source "$GITHUB_WORKSPACE/$INPUT" \
      --title "$REPORT_NAME"
    visualization_status=$?
  elif [[ "$svg_status" -eq 0 ]]; then
    visualization_status=1
  else
    visualization_status="$svg_status"
  fi
else
  schematic_dir="$report_dir/${REPORT_NAME}-schematic"
  mkdir -p "$schematic_dir" || exit 2
  chmod 777 "$schematic_dir" || exit 2
  docker_kicad sch export svg \
    --exclude-drawing-sheet \
    --output "/reports/${REPORT_NAME}-schematic" \
    "/workspace/$INPUT"
  svg_status=$?
  schematic_svg="$(find "$schematic_dir" -type f -name '*.svg' -print -quit)"

  if [[ "$svg_status" -eq 0 && -n "$schematic_svg" && -s "$report_dir/${REPORT_NAME}.error.json" ]]; then
    cp "$schematic_svg" "$report_dir/${REPORT_NAME}.base.svg"
    cp_status=$?
    if [[ "$cp_status" -ne 0 ]]; then
      visualization_status="$cp_status"
    else
      python3 "$GITHUB_WORKSPACE/.github/scripts/render-kicad-violations.py" \
        --kind sch \
        --svg "$report_dir/${REPORT_NAME}.base.svg" \
        --report "$report_dir/${REPORT_NAME}.error.json" \
        --text-report "$report_dir/${REPORT_NAME}.all.rpt" \
        --output "$report_dir/${REPORT_NAME}.violations.svg" \
        --summary "$report_dir/${REPORT_NAME}.summary.md" \
        --title "$REPORT_NAME"
      visualization_status=$?
    fi
  elif [[ "$svg_status" -eq 0 ]]; then
    visualization_status=1
  else
    visualization_status="$svg_status"
  fi
fi

if [[ ! -f "$report_dir/${REPORT_NAME}.summary.md" ]]; then
  printf '%s\n\n%s\n' \
    "## KiCad visualization: ${REPORT_NAME}" \
    "The annotated SVG could not be generated (status ${visualization_status})." \
    > "$report_dir/${REPORT_NAME}.summary.md"
fi

printf 'full_status=%s\nerror_status=%s\n' "$full_status" "$error_status" \
  > "$report_dir/${REPORT_NAME}.status"

failure=0
if [[ "$full_status" -ne 0 && "$full_status" -ne 5 ]]; then
  failure="$full_status"
fi
if [[ "$error_status" -ne 0 ]]; then
  failure="$error_status"
fi
if [[ "$visualization_status" -ne 0 && "$failure" -eq 0 ]]; then
  failure="$visualization_status"
fi
exit "$failure"
