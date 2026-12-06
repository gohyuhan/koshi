#!/bin/bash
#
# Installs koshi.
#
# Linux: downloads the release archive for this CPU from GitHub, checks the
# koshi binary in it, and installs it as /usr/local/bin/koshi.
# macOS: installs koshi with Homebrew, as the formula gohyuhan/koshi/koshi,
# or updates it to the newest release when Homebrew installed it.
#
# On a terminal, the script draws the koshi logo, asks what to do with one
# keypress, and shows each long step on one animated progress line. When
# stdout is not a terminal, or TERM is dumb, it prints plain lines and takes
# the default action. NO_COLOR set to a non-empty value turns colors off.
#
# The script runs on bash 3.2 and newer.

set -e

# The release this script installs on Linux
release_version="v0.6.0"
release_version_number="${release_version#v}"

escape=$'\033'

# ── Terminal ─────────────────────────────────────────────────────────────────

# Terminal output: stdout is a terminal and TERM is not dumb. The logo
# animation, the progress line, and the menu redraw need it.
is_terminal_output=false
if [ -t 1 ] && [ "${TERM:-}" != "dumb" ]; then
  is_terminal_output=true
fi

# Key input: terminal output and a /dev/tty that this process can open.
# "curl ... | bash" gives the script on standard input, so keys come from
# /dev/tty.
can_read_keys=false
if [ "${is_terminal_output}" = true ] && (: </dev/tty) 2>/dev/null; then
  can_read_keys=true
fi

uses_color=false
if [ "${is_terminal_output}" = true ] && [ -z "${NO_COLOR:-}" ]; then
  uses_color=true
fi

# Prints the escape that sets the text color to the given red, green, and
# blue values, or to the 256-color index when COLORTERM is not truecolor or
# 24bit. Prints nothing when uses_color is false.
format_color_escape() {
  if [ "${uses_color}" != true ]; then
    return 0
  fi
  case "${COLORTERM:-}" in
  truecolor | 24bit) printf '%s[38;2;%s;%s;%sm' "${escape}" "$1" "$2" "$3" ;;
  *) printf '%s[38;5;%sm' "${escape}" "$4" ;;
  esac
}

reset_style=""
bold=""
dim=""
red=""
if [ "${uses_color}" = true ]; then
  reset_style="${escape}[0m"
  bold="${escape}[1m"
  dim="${escape}[2m"
  red="${escape}[31m"
fi

# koshi's default theme colors. The 256-color index is the nearest xterm color.
ramp_start_color=$(format_color_escape 208 165 255 183)
ramp_end_color=$(format_color_escape 125 188 255 111)
accent_color=$(format_color_escape 245 194 255 225)
focused_border_color=$(format_color_escape 0 175 215 38)
attention_color=$(format_color_escape 255 175 0 214)

# The start of a redrawn line: carriage return, then erase to the end of the
# line. Empty when stdout is not a terminal.
line_start=""
if [ "${is_terminal_output}" = true ]; then
  line_start=$'\r'"${escape}[K"
fi

supports_unicode=false
case "${LC_ALL:-${LC_CTYPE:-${LANG:-}}}" in
*UTF-8* | *utf-8* | *UTF8* | *utf8*) supports_unicode=true ;;
esac
case "${TERM_PROGRAM:-}" in
Apple_Terminal | iTerm.app | vscode | WezTerm) supports_unicode=true ;;
esac

if [ "${supports_unicode}" = true ]; then
  progress_full="█"
  progress_empty="░"
  check_mark="✓"
  cross_mark="✗"
  menu_pointer="›"
  menu_hint="↑ ↓ and Enter, or press a key"
  spinner_frames=(⠋ ⠙ ⠹ ⠸ ⠼ ⠴ ⠦ ⠧ ⠇ ⠏)
else
  progress_full="#"
  progress_empty="-"
  check_mark="ok"
  cross_mark="x"
  menu_pointer=">"
  menu_hint="Up, Down and Enter, or press a key"
  spinner_frames=('-' '\' '|' '/')
fi

PROGRESS_BAR_WIDTH_CELLS=28
MINIMUM_PROGRESS_BAR_WIDTH_CELLS=8

# The color of each progress bar cell at the full width of
# PROGRESS_BAR_WIDTH_CELLS: the theme ramp, from ramp start (#d0a5ff) at the
# left end to ramp end (#7dbcff) at the right end. The 256-color fallback
# takes the indexes 183, 147, and 111, one per third of the bar.
progress_bar_colors=()
if [ "${uses_color}" = true ]; then
  for ((cell_index = 0; cell_index < PROGRESS_BAR_WIDTH_CELLS; cell_index++)); do
    progress_bar_colors[cell_index]=$(format_color_escape \
      $((208 - 83 * cell_index / (PROGRESS_BAR_WIDTH_CELLS - 1))) \
      $((165 + 23 * cell_index / (PROGRESS_BAR_WIDTH_CELLS - 1))) \
      255 \
      $((183 - 36 * (cell_index * 3 / PROGRESS_BAR_WIDTH_CELLS))))
  done
fi

print_step_done() {
  printf '  %s%s%s %s\n' "${focused_border_color}" "${check_mark}" "${reset_style}" "$1"
}

print_note() {
  printf '  %s%s%s\n' "${dim}" "$1" "${reset_style}"
}

print_warning() {
  printf '  %s%s%s\n' "${attention_color}" "$1" "${reset_style}"
}

log_error() {
  printf '  %s%s %s%s\n' "${red}" "${cross_mark}" "$1" "${reset_style}" >&2
}

hide_cursor() {
  if [ "${is_terminal_output}" = true ]; then
    printf '%s[?25l' "${escape}"
    is_cursor_hidden=true
  fi
}

show_cursor() {
  if [ "${is_cursor_hidden}" = true ]; then
    printf '%s[?25h' "${escape}"
    is_cursor_hidden=false
  fi
}

# ── Exit ─────────────────────────────────────────────────────────────────────

staging_directory=""
staged_binary_path=""
is_staged_binary_owned_by_root=false
worker_pid=""
animation_pid=""
saved_tty_state=""
is_cursor_hidden=false
homebrew_brew_path=""
homebrew_prefix=""
homebrew_formula_to_restore=""

# Runs from the EXIT trap, and before koshi starts in place of this script.
# Stops the progress animation and the background download or Homebrew run,
# and waits until each has ended. Links homebrew_formula_to_restore again when
# it is set and <prefix>/bin/koshi links to no formula. Erases a half-drawn
# progress line, shows the cursor, restores the /dev/tty settings that the
# menu changed, and deletes the staged copy and the staging directory.
clean_up_installation() {
  if [ -n "${animation_pid}" ]; then
    kill "${animation_pid}" 2>/dev/null || true
    wait "${animation_pid}" 2>/dev/null || true
    animation_pid=""
  fi
  if [ -n "${worker_pid}" ]; then
    kill "${worker_pid}" 2>/dev/null || true
    wait "${worker_pid}" 2>/dev/null || true
    worker_pid=""
  fi
  if [ -n "${homebrew_formula_to_restore}" ] && [ -z "$(find_linked_homebrew_formula "${homebrew_prefix}")" ]; then
    if "${homebrew_brew_path}" link "${homebrew_formula_to_restore}" >/dev/null 2>&1; then
      print_note "${homebrew_formula_to_restore} is linked as koshi again."
    fi
    homebrew_formula_to_restore=""
  fi
  if [ "${is_cursor_hidden}" = true ]; then
    printf '%s' "${line_start}"
    show_cursor
  fi
  if [ -n "${saved_tty_state}" ]; then
    stty "${saved_tty_state}" </dev/tty 2>/dev/null || true
    saved_tty_state=""
  fi
  if [ -n "${staged_binary_path}" ] && [ -e "${staged_binary_path}" ]; then
    if [ "${is_staged_binary_owned_by_root}" = true ]; then
      sudo rm -f "${staged_binary_path}"
    else
      rm -f "${staged_binary_path}"
    fi
  fi
  if [ -n "${staging_directory}" ]; then
    rm -rf "${staging_directory}"
  fi
}

# HUP, INT, and TERM end the script with status 1, which runs the EXIT trap.
trap clean_up_installation EXIT
trap 'exit 1' HUP INT TERM

# ── Logo ─────────────────────────────────────────────────────────────────────

# The logo is a picture of LOGO_PIXEL_WIDTH by LOGO_PIXEL_HEIGHT pixels: one
# block that splits like koshi panes. A vertical cut at column 9 splits it
# into a left and a right pane. A cut at row 4 splits the right pane into a
# top and a bottom pane. A cut at row 7 splits that bottom pane again.
#
# With Unicode, each text row shows 2 pixel rows with the half blocks ▀ and
# ▄, so a cut is one pixel thin in both directions. Two pixels in one text
# row never have two different colors: every color border is a cut row or the
# cut column. Without Unicode, each pixel row is one text row of #
# characters.
#
# Pixel colors are numbers: 0 empty, 1 hover border (#af5fff), 2 ramp start
# (#d0a5ff), 3 ramp end (#7dbcff), 4 accent (#f5c2ff), 5 focused border
# (#00afd7). With is_logo_monochrome true, every pixel draws in the terminal's
# default text color.
LOGO_PIXEL_WIDTH=20
LOGO_PIXEL_HEIGHT=10
LOGO_VERTICAL_CUT_COLUMN=9
LOGO_RIGHT_CUT_ROW=4
LOGO_LOWER_CUT_ROW=7
hover_border_color=$(format_color_escape 175 95 255 135)
logo_colors=("" "${hover_border_color}" "${ramp_start_color}" "${ramp_end_color}" "${accent_color}" "${focused_border_color}")

# The logo state that draw_logo_frame draws.
# logo_revealed_row_count: pixel rows shown, from the top.
# logo_vertical_cut_length: pixels of the vertical cut, from the top.
# logo_right_cut_length, logo_lower_cut_length: pixels of each right-side
# cut, from the left edge of the right pane.
# logo_split_count: 0 to 3, the cuts that have finished. The whole block is
# hover border. After the vertical cut, the left pane is ramp start and the
# right pane ramp end. After the cut at row 4, the top right pane is accent.
# After the cut at row 7, the bottom right pane is focused border.
logo_revealed_row_count=0
logo_vertical_cut_length=0
logo_right_cut_length=0
logo_lower_cut_length=0
logo_split_count=0
is_logo_monochrome=false
logo_text_row_count=0
is_logo_drawn=false

# Sets logo_pixel_color to the color number of the pixel at pixel_row and
# pixel_column in the current logo state.
find_logo_pixel_color() {
  local pixel_row=$1 pixel_column=$2
  local right_pane_column=$((pixel_column - LOGO_VERTICAL_CUT_COLUMN - 1))

  logo_pixel_color=0
  if ((pixel_row >= logo_revealed_row_count)); then
    return 0
  fi
  if ((pixel_column == LOGO_VERTICAL_CUT_COLUMN && pixel_row < logo_vertical_cut_length)); then
    return 0
  fi
  if ((right_pane_column >= 0 && pixel_row == LOGO_RIGHT_CUT_ROW && right_pane_column < logo_right_cut_length)); then
    return 0
  fi
  if ((right_pane_column >= 0 && pixel_row == LOGO_LOWER_CUT_ROW && right_pane_column < logo_lower_cut_length)); then
    return 0
  fi
  if ((logo_split_count == 0)); then
    logo_pixel_color=1
  elif ((right_pane_column < 0)); then
    logo_pixel_color=2
  elif ((logo_split_count >= 2 && pixel_row < LOGO_RIGHT_CUT_ROW)); then
    logo_pixel_color=4
  elif ((logo_split_count >= 3 && pixel_row > LOGO_LOWER_CUT_ROW)); then
    logo_pixel_color=5
  else
    logo_pixel_color=3
  fi
}

# Draws the logo in its current state, indented by 2 columns. Every frame
# after the first draws over the one before.
draw_logo_frame() {
  local text_row_index pixel_column top_color bottom_color frame=""
  local colors=("${logo_colors[@]}")

  if [ "${is_logo_monochrome}" = true ]; then
    colors=("" "" "" "" "" "")
  fi

  if [ "${is_logo_drawn}" = true ]; then
    frame="${escape}[${logo_text_row_count}A"
  fi
  if [ "${supports_unicode}" != true ]; then
    logo_text_row_count=${LOGO_PIXEL_HEIGHT}
    for ((text_row_index = 0; text_row_index < LOGO_PIXEL_HEIGHT; text_row_index++)); do
      frame+="${line_start}  "
      for ((pixel_column = 0; pixel_column < LOGO_PIXEL_WIDTH; pixel_column++)); do
        find_logo_pixel_color "${text_row_index}" "${pixel_column}"
        if ((logo_pixel_color == 0)); then
          frame+=" "
        else
          frame+="${colors[logo_pixel_color]}#${reset_style}"
        fi
      done
      frame+=$'\n'
    done
  else
    logo_text_row_count=$((LOGO_PIXEL_HEIGHT / 2))
    for ((text_row_index = 0; text_row_index < logo_text_row_count; text_row_index++)); do
      frame+="${line_start}  "
      for ((pixel_column = 0; pixel_column < LOGO_PIXEL_WIDTH; pixel_column++)); do
        find_logo_pixel_color $((text_row_index * 2)) "${pixel_column}"
        top_color=${logo_pixel_color}
        find_logo_pixel_color $((text_row_index * 2 + 1)) "${pixel_column}"
        bottom_color=${logo_pixel_color}
        if ((top_color == 0 && bottom_color == 0)); then
          frame+=" "
        elif ((bottom_color == 0)); then
          frame+="${colors[top_color]}▀${reset_style}"
        elif ((top_color == 0)); then
          frame+="${colors[bottom_color]}▄${reset_style}"
        else
          frame+="${colors[top_color]}█${reset_style}"
        fi
      done
      frame+=$'\n'
    done
  fi
  printf '%s' "${frame}"
  is_logo_drawn=true
}

# Draws the logo. On terminal output it animates: the block fills from the
# top, the vertical cut runs down, the cut at row 4 runs right, and the cut at
# row 7 runs right. Each finished cut recolors the panes, and the finished
# logo turns to the default text color. Otherwise the finished logo prints
# once in the default text color.
show_logo() {
  if [ "${can_read_keys}" = true ]; then
    start_reading_keys
  fi
  printf '\n'
  if [ "${is_terminal_output}" != true ]; then
    logo_revealed_row_count=${LOGO_PIXEL_HEIGHT}
    logo_vertical_cut_length=${LOGO_PIXEL_HEIGHT}
    logo_right_cut_length=${LOGO_PIXEL_WIDTH}
    logo_lower_cut_length=${LOGO_PIXEL_WIDTH}
    logo_split_count=3
    is_logo_monochrome=true
    draw_logo_frame
    return 0
  fi

  hide_cursor
  while ((logo_revealed_row_count < LOGO_PIXEL_HEIGHT)); do
    logo_revealed_row_count=$((logo_revealed_row_count + 1))
    draw_logo_frame
    sleep 0.03
  done
  sleep 0.2
  while ((logo_vertical_cut_length < LOGO_PIXEL_HEIGHT)); do
    logo_vertical_cut_length=$((logo_vertical_cut_length + 1))
    draw_logo_frame
    sleep 0.03
  done
  logo_split_count=1
  draw_logo_frame
  sleep 0.2
  while ((logo_right_cut_length < LOGO_PIXEL_WIDTH - LOGO_VERTICAL_CUT_COLUMN - 1)); do
    logo_right_cut_length=$((logo_right_cut_length + 1))
    draw_logo_frame
    sleep 0.025
  done
  logo_split_count=2
  draw_logo_frame
  sleep 0.2
  while ((logo_lower_cut_length < LOGO_PIXEL_WIDTH - LOGO_VERTICAL_CUT_COLUMN - 1)); do
    logo_lower_cut_length=$((logo_lower_cut_length + 1))
    draw_logo_frame
    sleep 0.025
  done
  logo_split_count=3
  draw_logo_frame
  sleep 0.45
  is_logo_monochrome=true
  draw_logo_frame
  sleep 0.2
  show_cursor
}

show_title() {
  printf '\n  %skoshi installer%s\n' "${bold}" "${reset_style}"
  printf '  %sSplit panes and tabs in one terminal window%s\n\n' "${dim}" "${reset_style}"
}

# ── Menu ─────────────────────────────────────────────────────────────────────

# The menu options. Option N has the key menu_keys[N], the text
# menu_labels[N], and the action menu_actions[N]. The action "none" ends the
# script with nothing changed.
menu_keys=()
menu_labels=()
menu_actions=()
default_menu_index=0
selected_menu_index=0
chosen_menu_action=""
menu_key=""

add_menu_option() {
  menu_keys+=("$1")
  menu_labels+=("$2")
  menu_actions+=("$3")
}

# Draws the menu options. The selected option has the pointer and bold text;
# the default option ends with "(default)". is_redraw true first moves the
# cursor up over the options drawn before.
draw_menu() {
  local is_redraw=$1 option_index line

  if [ "${is_redraw}" = true ]; then
    printf '%s[%sA' "${escape}" "${#menu_keys[@]}"
  fi
  for ((option_index = 0; option_index < ${#menu_keys[@]}; option_index++)); do
    if ((option_index == selected_menu_index)); then
      line="${accent_color}${menu_pointer}${reset_style} ${bold}${menu_keys[option_index]}  ${menu_labels[option_index]}${reset_style}"
    else
      line="  ${dim}${menu_keys[option_index]}  ${menu_labels[option_index]}${reset_style}"
    fi
    if ((option_index == default_menu_index)); then
      line+=" ${dim}(default)${reset_style}"
    fi
    printf '%s  %s\n' "${line_start}" "${line}"
  done
}

# Reads one key from /dev/tty into menu_key: "up" (Up arrow, k), "down" (Down
# arrow, j), "enter" (Enter, Space), "cancel" (Esc alone, or /dev/tty at its
# end), "ignored" (any other escape sequence), or the typed character in lower
# case. After Esc, the next 2 characters are read for at most 1 second.
read_menu_key() {
  local key="" escape_sequence=""

  if ! IFS= read -rsn1 key </dev/tty; then
    menu_key=cancel
    return 0
  fi
  case "${key}" in
  "" | " ") menu_key=enter ;;
  "${escape}")
    IFS= read -rsn2 -t 1 escape_sequence </dev/tty || escape_sequence=""
    case "${escape_sequence}" in
    "[A" | "OA") menu_key=up ;;
    "[B" | "OB") menu_key=down ;;
    "") menu_key=cancel ;;
    *) menu_key=ignored ;;
    esac
    ;;
  k | K) menu_key=up ;;
  j | J) menu_key=down ;;
  *) menu_key=$(printf '%s' "${key}" | tr 'A-Z' 'a-z') ;;
  esac
}

# Turns off echo on /dev/tty, and saves its settings for stop_reading_keys
# and clean_up_installation. Echo stays off from the logo to the end of the
# script.
start_reading_keys() {
  saved_tty_state=$(stty -g </dev/tty 2>/dev/null || true)
  stty -echo </dev/tty 2>/dev/null || true
}

# Discards the keys typed on /dev/tty that no read has taken yet.
discard_typed_keys() {
  local tty_state

  tty_state=$(stty -g </dev/tty 2>/dev/null) || return 0
  stty -icanon min 0 time 0 </dev/tty 2>/dev/null || return 0
  dd bs=1024 count=1 </dev/tty >/dev/null 2>&1 || true
  stty "${tty_state}" </dev/tty 2>/dev/null || true
}

stop_reading_keys() {
  if [ -n "${saved_tty_state}" ]; then
    stty "${saved_tty_state}" </dev/tty 2>/dev/null || true
    saved_tty_state=""
  fi
}

# Sets chosen_menu_action to the action the user picks. Up and Down move the
# pointer, Enter picks the option under it, an option's key picks that option,
# and Esc picks "none". Without key input, the default option is picked and a
# line says so.
choose_menu_action() {
  local option_index

  selected_menu_index=${default_menu_index}
  if [ "${can_read_keys}" = true ]; then
    discard_typed_keys
  fi
  printf '  %sChoose an action%s' "${bold}" "${reset_style}"
  if [ "${can_read_keys}" != true ]; then
    printf '\n\n'
    draw_menu false
    printf '\n  No terminal to read a key from; choosing: %s\n\n' "${menu_labels[selected_menu_index]}"
    chosen_menu_action=${menu_actions[selected_menu_index]}
    return 0
  fi
  printf '  %s%s%s\n\n' "${dim}" "${menu_hint}" "${reset_style}"

  hide_cursor
  draw_menu false
  while :; do
    read_menu_key
    case "${menu_key}" in
    up) selected_menu_index=$(((selected_menu_index + ${#menu_keys[@]} - 1) % ${#menu_keys[@]})) ;;
    down) selected_menu_index=$(((selected_menu_index + 1) % ${#menu_keys[@]})) ;;
    enter) break ;;
    cancel)
      for ((option_index = 0; option_index < ${#menu_keys[@]}; option_index++)); do
        if [ "${menu_actions[option_index]}" = none ]; then
          selected_menu_index=${option_index}
        fi
      done
      break
      ;;
    *)
      for ((option_index = 0; option_index < ${#menu_keys[@]}; option_index++)); do
        if [ "${menu_keys[option_index]}" = "${menu_key}" ]; then
          selected_menu_index=${option_index}
          break 2
        fi
      done
      ;;
    esac
    draw_menu true
  done
  draw_menu true
  printf '\n'
  show_cursor
  chosen_menu_action=${menu_actions[selected_menu_index]}
}

# Asks "Start koshi now? [Y/n]" when keys can be read. Enter, Space, or y
# deletes the staging files and replaces this script with koshi_path, with
# /dev/tty as its standard input. n or Esc returns.
offer_to_start_koshi() {
  local koshi_path=$1

  if [ "${can_read_keys}" != true ]; then
    return 0
  fi
  discard_typed_keys
  printf '\n  %sStart koshi now?%s %s[Y/n]%s ' "${bold}" "${reset_style}" "${dim}" "${reset_style}"
  while :; do
    read_menu_key
    case "${menu_key}" in
    enter | y)
      stop_reading_keys
      printf 'y\n\n'
      clean_up_installation
      trap - EXIT
      exec "${koshi_path}" </dev/tty
      ;;
    n | cancel)
      printf 'n\n'
      return 0
      ;;
    esac
  done
}

# ── Progress line ────────────────────────────────────────────────────────────

progress_label=""
progress_fraction_permille=-1

progress_bar_width_cells=${PROGRESS_BAR_WIDTH_CELLS}
progress_label_width_columns=0

# Fits the progress line into terminal_column_count columns, less 1. The
# line is "  ", the spinner, " ", the bar, " ", the title, " ", and the label.
# The label gets up to 20 columns, the bar the rest, from
# MINIMUM_PROGRESS_BAR_WIDTH_CELLS to PROGRESS_BAR_WIDTH_CELLS cells, and the
# label then gets what the bar leaves. Example: 80 columns and the title
# "Downloading" give a bar of 28 cells and a label of 34 columns.
compute_progress_line_widths() {
  local terminal_column_count=$1 title=$2 free_column_count

  free_column_count=$((terminal_column_count - 1 - 6 - ${#title}))
  progress_bar_width_cells=$((free_column_count - 20))
  if ((progress_bar_width_cells > PROGRESS_BAR_WIDTH_CELLS)); then
    progress_bar_width_cells=${PROGRESS_BAR_WIDTH_CELLS}
  elif ((progress_bar_width_cells < MINIMUM_PROGRESS_BAR_WIDTH_CELLS)); then
    progress_bar_width_cells=${MINIMUM_PROGRESS_BAR_WIDTH_CELLS}
  fi
  progress_label_width_columns=$((free_column_count - progress_bar_width_cells))
  if ((progress_label_width_columns < 0)); then
    progress_label_width_columns=0
  fi
}

# Draws the progress line: a spinner frame, a bar of progress_bar_width_cells
# cells, the title in bold, and progress_label cut to
# progress_label_width_columns. With progress_fraction_permille 0 to 1000, the
# bar fills from the left to that fraction. With -1, a run of 8 filled cells
# sweeps across the bar, one cell per step.
draw_progress_line() {
  local step=$1 title=$2 cell_index is_filled sweep_distance bar=""

  for ((cell_index = 0; cell_index < progress_bar_width_cells; cell_index++)); do
    is_filled=false
    if ((progress_fraction_permille >= 0)); then
      if ((cell_index < progress_fraction_permille * progress_bar_width_cells / 1000)); then
        is_filled=true
      fi
    else
      sweep_distance=$((step % (progress_bar_width_cells + 8) - cell_index))
      if ((sweep_distance >= 0 && sweep_distance < 8)); then
        is_filled=true
      fi
    fi
    if [ "${is_filled}" = true ]; then
      bar+="${reset_style}${progress_bar_colors[cell_index * (PROGRESS_BAR_WIDTH_CELLS - 1) / (progress_bar_width_cells - 1)]}${progress_full}"
    else
      bar+="${reset_style}${dim}${progress_empty}"
    fi
  done
  printf '%s  %s%s%s %s%s %s%s%s %s' "${line_start}" "${ramp_start_color}" \
    "${spinner_frames[step % ${#spinner_frames[@]}]}" "${reset_style}" "${bar}" \
    "${reset_style}" "${bold}" "${title}" "${reset_style}" "${progress_label:0:progress_label_width_columns}"
}

# On terminal output, starts a background process that every 80 ms runs
# update_function, which sets progress_label and progress_fraction_permille,
# and draws the progress line. The line fits the column count that
# "stty size" reports for /dev/tty when the animation starts, or 80 columns
# when /dev/tty has none. Otherwise prints "<title>..." once.
start_progress_animation() {
  local title=$1 update_function=$2

  if [ "${is_terminal_output}" != true ]; then
    printf '  %s...\n' "${title}"
    return 0
  fi
  local terminal_size terminal_column_count=80

  terminal_size=$(stty size </dev/tty 2>/dev/null || true)
  if [ -n "${terminal_size##* }" ] && [ "${terminal_size##* }" -gt 0 ] 2>/dev/null; then
    terminal_column_count=${terminal_size##* }
  fi
  compute_progress_line_widths "${terminal_column_count}" "${title}"
  hide_cursor
  (
    trap - EXIT
    set +e
    animation_step=0
    while :; do
      "${update_function}"
      draw_progress_line "${animation_step}" "${title}"
      animation_step=$((animation_step + 1))
      sleep 0.08
    done
  ) &
  animation_pid=$!
}

# Stops the progress animation, erases the progress line, and shows the
# cursor.
stop_progress_animation() {
  if [ -z "${animation_pid}" ]; then
    return 0
  fi
  kill "${animation_pid}" 2>/dev/null || true
  wait "${animation_pid}" 2>/dev/null || true
  animation_pid=""
  printf '%s' "${line_start}"
  show_cursor
}

# Sets the variable named by the second argument to the byte count in the
# first, in mebibytes with one decimal, rounded down: 4404019 gives "4.2".
format_megabytes() {
  printf -v "$2" '%d.%d' $(($1 / 1048576)) $(($1 % 1048576 * 10 / 1048576))
}

# Prints a line that names the koshi that the PATH finds, when it is not
# koshi_path. Otherwise prints how to run koshi.
print_path_check() {
  local koshi_path=$1 path_koshi_path

  hash -r
  path_koshi_path=$(command -v koshi 2>/dev/null || true)
  if [ "${path_koshi_path}" = "${koshi_path}" ]; then
    printf '  Run it with: %skoshi%s\n' "${bold}" "${reset_style}"
  elif [ -z "${path_koshi_path}" ]; then
    print_warning "${koshi_path%/*} is not on PATH. Add it to PATH, then run: koshi"
  else
    print_warning "The PATH finds another koshi first: ${path_koshi_path}"
    print_warning "Put ${koshi_path%/*} before it in PATH, or run: ${koshi_path}"
  fi
}

# ── Linux ────────────────────────────────────────────────────────────────────

installation_directory="/usr/local/bin"
installed_binary_path="${installation_directory}/koshi"

archive_path=""
response_headers_path=""
total_byte_count=""
release_archive_checksum=""

# Prints the Content-Length of the last response in response_headers_path when
# that response has status 200. Prints nothing before then. curl writes one
# header block per response, the redirects included.
read_final_content_length() {
  tr -d '\r' <"${response_headers_path}" | awk '
    /^HTTP\// { status = $2; size = "" }
    tolower($1) == "content-length:" { size = $2 }
    END { if (status == "200" && size != "") print size }'
}

# Sets progress_label and progress_fraction_permille from the bytes in
# archive_path and the final Content-Length. Without a Content-Length, the
# label shows the bytes so far and the bar sweeps.
update_download_progress() {
  local downloaded_byte_count=0 downloaded_megabytes total_megabytes

  if [ -f "${archive_path}" ]; then
    downloaded_byte_count=$(wc -c <"${archive_path}")
  fi
  if [ -z "${total_byte_count}" ] && [ -f "${response_headers_path}" ]; then
    total_byte_count=$(read_final_content_length)
  fi
  format_megabytes "${downloaded_byte_count}" downloaded_megabytes
  if [ -n "${total_byte_count}" ] && ((total_byte_count > 0)); then
    format_megabytes "${total_byte_count}" total_megabytes
    progress_fraction_permille=$((downloaded_byte_count * 1000 / total_byte_count))
    if ((progress_fraction_permille > 1000)); then
      progress_fraction_permille=1000
    fi
    progress_label="${downloaded_megabytes} / ${total_megabytes} MB  $((progress_fraction_permille / 10))%"
  else
    progress_fraction_permille=-1
    progress_label="${downloaded_megabytes} MB"
  fi
}

# Run the staged copy with --version, as this user. A first line on standard
# output other than "koshi <release version number>" ends the script with
# status 1, which runs the EXIT trap. What the copy writes on standard error
# shows on the terminal.
validate_staged_binary() {
  staged_version_line="$("${staged_binary_path}" --version | head -n 1)"
  if [ "${staged_version_line}" != "koshi ${release_version_number}" ]; then
    log_error "The new koshi printed '${staged_version_line}' for --version, not 'koshi ${release_version_number}'"
    exit 1
  fi
}

# Sets release_archive_checksum to the SHA-256 checksum, in lowercase, of the
# row of the checksums file at checksums_path that names archive_file_name. A
# row is "<checksum> <file name>" with blanks between, as "shasum -a 256"
# writes it. No row, more than one row, a row with a third field, or a
# checksum that is not 64 hex digits logs the problem and ends the script with
# status 1. Example: a row of 64 hex digits "AB12...EF" and
# koshi-v0.6.0-linux-amd64.tar.gz gives "ab12...ef".
find_release_archive_checksum() {
  local checksums_path=$1 archive_file_name=$2 checksum_row_result

  checksum_row_result=$(awk -v archive_file_name="${archive_file_name}" '
    { sub(/\r$/, "") }
    $2 == archive_file_name && problem == "" {
      if (NF != 2) {
        problem = "a malformed row"
      } else if (length($1) != 64 || $1 !~ /^[0-9A-Fa-f]+$/) {
        problem = "an invalid SHA-256 checksum"
      } else if (checksum != "") {
        problem = "multiple rows"
      } else {
        checksum = tolower($1)
      }
    }
    END {
      if (problem == "" && checksum == "") problem = "no row"
      if (problem != "") print "problem " problem
      else print "checksum " checksum
    }' "${checksums_path}")
  case "${checksum_row_result}" in
  "checksum "*) release_archive_checksum=${checksum_row_result#checksum } ;;
  *)
    log_error "checksums.txt has ${checksum_row_result#problem } for release archive ${archive_file_name}"
    exit 1
    ;;
  esac
}

install_on_linux() {
  local architecture_name architecture_slug installed_version_line
  local existing_koshi_path needs_sudo=false download_status
  local archive_file_name release_archive_url binary_path archive_megabytes
  local checksums_url checksums_path computed_archive_checksum

  # Detect Architecture
  architecture_name="$(uname -m)"
  case "${architecture_name}" in
  x86_64) architecture_slug=amd64 ;;
  aarch64) architecture_slug=arm64 ;;
  *)
    log_error "Unsupported architecture: ${architecture_name}"
    exit 1
    ;;
  esac

  show_logo
  show_title
  if ! command -v sha256sum >/dev/null 2>&1; then
    log_error "sha256sum is not installed. The installer checks the release archive with it."
    exit 1
  fi
  print_note "koshi ${release_version_number} for linux-${architecture_slug}"
  printf '\n'

  existing_koshi_path=$(command -v koshi 2>/dev/null || true)
  if [ -x "${installed_binary_path}" ]; then
    installed_version_line=$("${installed_binary_path}" --version 2>/dev/null | head -n 1 || true)
    printf '  %s is installed at %s\n\n' "${installed_version_line:-koshi}" "${installed_binary_path}"
    if [ "${installed_version_line}" = "koshi ${release_version_number}" ]; then
      add_menu_option y "Reinstall koshi ${release_version_number}" install
    else
      add_menu_option y "Install koshi ${release_version_number} in its place" install
    fi
  elif [ -n "${existing_koshi_path}" ]; then
    printf '  Another koshi is on PATH: %s\n' "${existing_koshi_path}"
    printf '  koshi %s installs to %s beside it.\n' "${release_version_number}" "${installed_binary_path}"
    printf '  The one that comes first on PATH runs as koshi.\n\n'
    add_menu_option y "Install koshi ${release_version_number} beside it" install
  else
    add_menu_option y "Install koshi ${release_version_number}" install
  fi
  add_menu_option n "Do nothing" none
  choose_menu_action
  if [ "${chosen_menu_action}" = none ]; then
    printf '  Nothing changed.\n'
    exit 0
  fi

  # Create the install directory when it does not exist. When this user
  # cannot write or create it, sudo asks for the password once, here, before
  # any step starts.
  if [ -d "${installation_directory}" ]; then
    if [ ! -w "${installation_directory}" ]; then
      needs_sudo=true
    fi
  elif ! mkdir -p "${installation_directory}" 2>/dev/null; then
    needs_sudo=true
  fi
  if [ "${needs_sudo}" = true ]; then
    print_note "Installing to ${installation_directory} needs sudo."
    sudo -v
    if [ ! -d "${installation_directory}" ]; then
      sudo mkdir -p "${installation_directory}"
    fi
  fi

  # Construct download URL
  # Naming convention: koshi-v{version}-linux-{arch}.tar.gz
  archive_file_name="koshi-v${release_version_number}-linux-${architecture_slug}.tar.gz"
  release_archive_url="https://github.com/gohyuhan/koshi/releases/download/${release_version}/${archive_file_name}"
  checksums_url="https://github.com/gohyuhan/koshi/releases/download/${release_version}/checksums.txt"
  print_note "From ${release_archive_url}"

  # Download the release's checksums.txt and read the archive's checksum from
  # it before the archive downloads.
  staging_directory=$(mktemp -d)
  checksums_path="${staging_directory}/checksums.txt"
  if ! curl -fsSL "${checksums_url}" -o "${checksums_path}" 2>"${staging_directory}/download-error"; then
    log_error "Download failed: ${checksums_url}"
    sed 's/^/    /' "${staging_directory}/download-error" >&2
    exit 1
  fi
  find_release_archive_checksum "${checksums_path}" "${archive_file_name}"

  # Download in the background. The progress line reads the bytes on disk
  # and the size in the response headers.
  archive_path="${staging_directory}/${archive_file_name}"
  response_headers_path="${staging_directory}/response-headers"
  curl -fsSL -D "${response_headers_path}" "${release_archive_url}" \
    -o "${archive_path}" 2>"${staging_directory}/download-error" &
  worker_pid=$!
  start_progress_animation "Downloading" update_download_progress
  if wait "${worker_pid}"; then
    download_status=0
  else
    download_status=$?
  fi
  worker_pid=""
  stop_progress_animation
  if [ "${download_status}" -ne 0 ]; then
    log_error "Download failed: ${release_archive_url}"
    sed 's/^/    /' "${staging_directory}/download-error" >&2
    exit 1
  fi
  format_megabytes "$(wc -c <"${archive_path}")" archive_megabytes
  print_step_done "Downloaded ${archive_file_name} ${dim}(${archive_megabytes} MB)${reset_style}"

  # Check the archive's SHA-256 checksum against checksums.txt before anything
  # in it is extracted or run.
  computed_archive_checksum=$(sha256sum "${archive_path}" | awk '{ print tolower($1) }')
  if [ "${computed_archive_checksum}" != "${release_archive_checksum}" ]; then
    log_error "${archive_file_name} does not match checksums.txt: expected ${release_archive_checksum}, computed ${computed_archive_checksum}"
    exit 1
  fi
  print_step_done "Checked ${archive_file_name} against checksums.txt"

  # Extract
  tar -xzf "${archive_path}" -C "${staging_directory}"

  # Check the extracted binary
  binary_path="${staging_directory}/koshi"
  if [ ! -f "${binary_path}" ]; then
    log_error "Binary 'koshi' not found in extracted archive."
    exit 1
  fi
  print_step_done "Extracted koshi"

  # Copy the binary beside the installed one as koshi.koshi-update-<process id
  # of this shell>, set mode 755 on the copy, write the copy through to the
  # disk with sync (fsync on the copy) as this user, check that the copy
  # prints its version, and rename the copy over the installed one in one
  # step. A failed step, HUP, INT, or TERM runs the EXIT trap, which deletes
  # the copy and the staging directory. The installed binary is then the old
  # one or the complete new one.
  staged_binary_path="${installation_directory}/koshi.koshi-update-$$"
  if [ "${needs_sudo}" = true ]; then
    is_staged_binary_owned_by_root=true
    sudo cp "${binary_path}" "${staged_binary_path}"
    sudo chmod 755 "${staged_binary_path}"
    sync "${staged_binary_path}"
    validate_staged_binary
    sudo mv -f "${staged_binary_path}" "${installed_binary_path}"
  else
    cp "${binary_path}" "${staged_binary_path}"
    chmod 755 "${staged_binary_path}"
    sync "${staged_binary_path}"
    validate_staged_binary
    mv -f "${staged_binary_path}" "${installed_binary_path}"
  fi
  print_step_done "Checked the new koshi: it prints koshi ${release_version_number}"
  print_step_done "Installed to ${installed_binary_path}"

  printf '\n  %skoshi %s is installed.%s\n' "${bold}" "${release_version_number}" "${reset_style}"
  print_path_check "${installed_binary_path}"
  offer_to_start_koshi "${installed_binary_path}"
}

# ── macOS ────────────────────────────────────────────────────────────────────

# The Homebrew formula of koshi in the tap gohyuhan/koshi. It installs the
# newest release.
homebrew_formula_name="koshi"
homebrew_tapped_formula_name="gohyuhan/koshi/${homebrew_formula_name}"
homebrew_log_path=""
homebrew_formula_to_unlink=""
homebrew_install_verb=""

# Sets progress_label to the last "==> " line Homebrew wrote, without the
# "==> ", and makes the bar sweep.
update_homebrew_progress() {
  local homebrew_step_line

  progress_fraction_permille=-1
  homebrew_step_line=$(grep '^==> ' "${homebrew_log_path}" 2>/dev/null | tail -n 1)
  homebrew_step_line=${homebrew_step_line#==> }
  if [ -n "${homebrew_step_line}" ]; then
    progress_label=${homebrew_step_line}
  fi
}

# Prints the formula name of the Homebrew keg that <prefix>/bin/koshi links
# to, such as koshi, or nothing when that file is not a link
# into <prefix>/Cellar. Example: the link ../Cellar/koshi@0.5.0/0.5.0/bin/koshi
# prints koshi@0.5.0.
find_linked_homebrew_formula() {
  local homebrew_prefix=$1 link_target cellar_path

  link_target=$(readlink "${homebrew_prefix}/bin/koshi" 2>/dev/null || true)
  case "${link_target}" in
  */Cellar/*/bin/koshi)
    cellar_path=${link_target#*/Cellar/}
    printf '%s' "${cellar_path%%/*}"
    ;;
  esac
}

# Runs the Homebrew steps of the chosen action, with every line they print on
# standard output: "brew unlink" of homebrew_formula_to_unlink when it is set,
# then "brew <homebrew_install_verb>" of the koshi formula, then "brew link"
# of the koshi formula when <prefix>/bin/koshi does not link to it yet. Each
# step runs as a child of this worker (run_brew_step). TERM stops the running
# step, waits until it has ended, and ends the worker with status 143.
run_homebrew_steps() {
  local brew_step_pid=""

  trap 'if [ -n "${brew_step_pid}" ]; then kill "${brew_step_pid}" 2>/dev/null; wait "${brew_step_pid}" || true; fi; exit 143' TERM
  if [ -n "${homebrew_formula_to_unlink}" ]; then
    printf '==> brew unlink %s\n' "${homebrew_formula_to_unlink}"
    run_brew_step unlink "${homebrew_formula_to_unlink}"
  fi
  printf '==> brew %s %s\n' "${homebrew_install_verb}" "${homebrew_tapped_formula_name}"
  run_brew_step "${homebrew_install_verb}" "${homebrew_tapped_formula_name}"
  if [ "$(find_linked_homebrew_formula "${homebrew_prefix}")" != "${homebrew_formula_name}" ]; then
    printf '==> brew link %s\n' "${homebrew_formula_name}"
    run_brew_step link "${homebrew_formula_name}"
  fi
}

# Runs brew with the arguments given in the background, sets brew_step_pid of
# run_homebrew_steps to its process id, and waits until it ends. Returns the
# status brew exits with.
run_brew_step() {
  "${homebrew_brew_path}" "$@" &
  brew_step_pid=$!
  wait "${brew_step_pid}"
}

install_on_macos() {
  local brew_candidate linked_formula_name
  local linked_version_line existing_koshi_path homebrew_status koshi_path
  local installed_version_line

  for brew_candidate in "$(command -v brew 2>/dev/null || true)" /opt/homebrew/bin/brew /usr/local/bin/brew; do
    if [ -n "${brew_candidate}" ] && [ -x "${brew_candidate}" ]; then
      homebrew_brew_path=${brew_candidate}
      break
    fi
  done

  show_logo
  show_title

  if [ -z "${homebrew_brew_path}" ]; then
    log_error "koshi installs on macOS with Homebrew, and Homebrew is not installed."
    log_error "Install Homebrew from https://brew.sh, then run this installer again."
    exit 1
  fi
  print_note "the newest koshi with Homebrew, as ${homebrew_tapped_formula_name}"
  printf '\n'

  homebrew_prefix=$("${homebrew_brew_path}" --prefix)
  koshi_path="${homebrew_prefix}/bin/koshi"
  linked_formula_name=$(find_linked_homebrew_formula "${homebrew_prefix}")
  existing_koshi_path=$(command -v koshi 2>/dev/null || true)
  if [ -n "${linked_formula_name}" ]; then
    linked_version_line=$("${koshi_path}" --version 2>/dev/null | head -n 1 || true)
    printf '  %s is installed with Homebrew, as %s.\n\n' "${linked_version_line:-koshi}" "${linked_formula_name}"
    if [ "${linked_formula_name}" = "${homebrew_formula_name}" ]; then
      homebrew_install_verb=upgrade
      add_menu_option y "Update koshi to the newest release" install
    else
      homebrew_formula_to_unlink=${linked_formula_name}
      homebrew_install_verb=install
      printf '  %s stays installed, unlinked. %s takes its place as koshi.\n\n' "${linked_formula_name}" "${homebrew_tapped_formula_name}"
      add_menu_option y "Switch to ${homebrew_tapped_formula_name}" install
    fi
  elif [ -e "${koshi_path}" ] || [ -n "${existing_koshi_path}" ]; then
    printf '  koshi at %s was not installed with Homebrew.\n\n' "${existing_koshi_path:-${koshi_path}}"
    printf '  Keep it, and update it with: %skoshi update%s\n' "${bold}" "${reset_style}"
    printf '  Or remove it, then run this installer again to install koshi with Homebrew.\n'
    exit 0
  else
    homebrew_install_verb=install
    add_menu_option y "Install koshi" install
  fi
  add_menu_option n "Do nothing" none
  choose_menu_action
  if [ "${chosen_menu_action}" = none ]; then
    printf '  Nothing changed.\n'
    exit 0
  fi

  staging_directory=$(mktemp -d)
  homebrew_log_path="${staging_directory}/homebrew.log"
  homebrew_formula_to_restore=${homebrew_formula_to_unlink}
  run_homebrew_steps >"${homebrew_log_path}" 2>&1 </dev/null &
  worker_pid=$!
  progress_label="starting Homebrew"
  start_progress_animation "Homebrew" update_homebrew_progress
  if wait "${worker_pid}"; then
    homebrew_status=0
  else
    homebrew_status=$?
  fi
  worker_pid=""
  stop_progress_animation
  if [ "${homebrew_status}" -eq 0 ]; then
    homebrew_formula_to_restore=""
  fi
  if [ "${homebrew_status}" -ne 0 ]; then
    log_error "Homebrew failed with status ${homebrew_status}:"
    sed 's/^/    /' "${homebrew_log_path}" >&2
    exit 1
  fi
  if [ -n "${homebrew_formula_to_unlink}" ]; then
    print_step_done "brew unlink ${homebrew_formula_to_unlink}"
  fi
  print_step_done "brew ${homebrew_install_verb} ${homebrew_tapped_formula_name}"
  print_step_done "Linked ${koshi_path} to ${homebrew_formula_name}"

  installed_version_line=$("${koshi_path}" --version 2>/dev/null | head -n 1 || true)
  printf '\n  %s%s is installed.%s\n' "${bold}" "${installed_version_line:-koshi}" "${reset_style}"
  print_path_check "${koshi_path}"
  offer_to_start_koshi "${koshi_path}"
}

# ── Start ────────────────────────────────────────────────────────────────────

operating_system_name="$(uname -s)"
case "${operating_system_name}" in
Linux*) install_on_linux ;;
Darwin*) install_on_macos ;;
*)
  log_error "Unsupported operating system: ${operating_system_name}"
  exit 1
  ;;
esac
