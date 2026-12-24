#!/usr/bin/env bash
# Shared templates are bundled as Flutter assets. This renderer is also used
# by packaging conformance tests; it never installs or launches an application.
desktop_value() {
  local value=$1
  value=${value//\\/\\\\}
  value=${value//$'\n'/\\n}
  value=${value//$'\r'/\\r}
  value=${value//$'\t'/\\t}
  printf '%s' "$value"
}

shell_exec() {
  local value=$1
  value=${value//\\/\\\\}
  value=${value//\"/\\\"}
  value=${value//\$/\\\$}
  value=${value//\`/\\\`}
  printf '"%s"' "$value"
}

desktop_exec() {
  local value
  value=$(shell_exec "$1")
  value=${value//%/%%}
  desktop_value "$value"
}

render_desktop_entry() {
  local template=$1 executable=$2 icon=$3 args=${4:-} line
  while IFS= read -r line || [[ -n "$line" ]]; do
    # Tolerate templates checked out with CRLF (Windows / core.autocrlf).
    line=${line%$'\r'}
    case "$line" in
      'Exec=@EXEC@')
        if [[ -n "$args" ]]; then
          printf 'Exec=%s %s\n' "$(desktop_exec "$executable")" "$args"
        else
          printf 'Exec=%s\n' "$(desktop_exec "$executable")"
        fi
        ;;
      'Icon=@ICON@') printf 'Icon=%s\n' "$(desktop_value "$icon")" ;;
      *) printf '%s\n' "$line" ;;
    esac
  done < "$template"
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  set -euo pipefail
  render_desktop_entry "$@"
fi
