# PowerShell install script for koshi
#
# Installs koshi.exe to %LOCALAPPDATA%\koshi and adds that folder to the user
# PATH. On a console that supports virtual terminal sequences, the script
# draws the koshi logo, asks what to do with one keypress, and shows the
# download on an animated progress line. When input or output is redirected,
# or the console does not support virtual terminal sequences, it prints plain
# lines and takes the default action. NO_COLOR set to a non-empty value turns
# colors off.
#
# This file holds ASCII characters only. Every other character it prints is
# built from its code point.
#
# The whole script runs in one script block: "irm ... | iex" leaves none of
# its functions or variables in the calling session. Functions change shared
# values through the hashtables logo_animation, action_menu, cursor, and
# progress_line.

& {
    # Every error stops the script, Write-Error included. Cmdlets draw no progress
    # bars of their own.
    $ErrorActionPreference = "Stop"
    $ProgressPreference = "SilentlyContinue"

    # Release version to install
    $release_version = "v0.6.0"
    $release_version_number = $release_version -replace "^v", ""

    $escape = [string][char]27
    $newline = [string][char]10

    # -- Terminal -------------------------------------------------------------

    # Terminal output: output is not redirected, the host is the console host, and
    # the console supports virtual terminal sequences. The logo animation, the
    # progress line, and the menu redraw need it.
    $is_terminal_output = (-not [Console]::IsOutputRedirected) -and ($Host.Name -eq "ConsoleHost") -and ($Host.UI.SupportsVirtualTerminal -eq $true)
    $can_read_keys = $is_terminal_output -and (-not [Console]::IsInputRedirected)
    $uses_color = $is_terminal_output -and [string]::IsNullOrEmpty($env:NO_COLOR)

    # Windows Terminal sets WT_SESSION, and editor terminals set TERM_PROGRAM.
    # Their fonts draw the braille spinner, the check mark, and the arrows. Other
    # consoles get ASCII marks. Both draw the block elements of the logo and the
    # progress bar.
    $supports_rich_glyphs = (-not [string]::IsNullOrEmpty($env:WT_SESSION)) -or (-not [string]::IsNullOrEmpty($env:TERM_PROGRAM))

    # Prints the escape that sets the text color to the given red, green, and blue
    # values, or "" when colors are off.
    function format_color_escape([int]$red, [int]$green, [int]$blue) {
        if (-not $uses_color) {
            return ""
        }
        return "${escape}[38;2;${red};${green};${blue}m"
    }

    $reset_style = ""
    $bold = ""
    $dim = ""
    $error_color = ""
    if ($uses_color) {
        $reset_style = "${escape}[0m"
        $bold = "${escape}[1m"
        $dim = "${escape}[2m"
        $error_color = "${escape}[31m"
    }

    # koshi's default theme colors.
    $hover_border_color = format_color_escape 175 95 255
    $ramp_start_color = format_color_escape 208 165 255
    $ramp_end_color = format_color_escape 125 188 255
    $accent_color = format_color_escape 245 194 255
    $focused_border_color = format_color_escape 0 175 215
    $attention_color = format_color_escape 255 175 0

    # The start of a redrawn line: carriage return, then erase to the end of the
    # line. Empty without terminal output.
    $line_start = ""
    if ($is_terminal_output) {
        $line_start = [string][char]13 + "${escape}[K"
    }

    $full_block = [string][char]0x2588
    $upper_half_block = [string][char]0x2580
    $lower_half_block = [string][char]0x2584
    $light_shade = [string][char]0x2591
    if ($supports_rich_glyphs) {
        $check_mark = [string][char]0x2713
        $cross_mark = [string][char]0x2717
        $menu_pointer = [string][char]0x203A
        $menu_hint = [string][char]0x2191 + " " + [char]0x2193 + " and Enter, or press a key"
        $spinner_frames = @(0x280B, 0x2819, 0x2839, 0x2838, 0x283C, 0x2834, 0x2826, 0x2827, 0x2807, 0x280F | ForEach-Object { [string][char]$_ })
    } else {
        $check_mark = "ok"
        $cross_mark = "x"
        $menu_pointer = ">"
        $menu_hint = "Up, Down and Enter, or press a key"
        $spinner_frames = @("-", "\", "|", "/")
    }

    $PROGRESS_BAR_WIDTH_CELLS = 28
    $MINIMUM_PROGRESS_BAR_WIDTH_CELLS = 8

    function write_text([string]$text) {
        [Console]::Out.Write($text)
    }

    function print_step_done([string]$text) {
        write_text "  ${focused_border_color}${check_mark}${reset_style} ${text}${newline}"
    }

    function print_note([string]$text) {
        write_text "  ${dim}${text}${reset_style}${newline}"
    }

    function print_warning([string]$text) {
        write_text "  ${attention_color}${text}${reset_style}${newline}"
    }

    # Stops the script with an error whose message is message, then detail on
    # the lines below it. The finally blocks run on the way out, and the catch
    # block at the end prints the message.
    function stop_installation([string]$message, [string]$detail) {
        if ($detail) {
            throw ($message + $newline + $detail)
        }
        throw $message
    }

    $cursor = @{ is_hidden = $false }

    function hide_cursor {
        if ($is_terminal_output) {
            write_text "${escape}[?25l"
            $cursor.is_hidden = $true
        }
    }

    function show_cursor {
        if ($cursor.is_hidden) {
            write_text "${escape}[?25h"
            $cursor.is_hidden = $false
        }
    }

    # -- Logo -----------------------------------------------------------------

    # The logo is a picture of LOGO_PIXEL_WIDTH by LOGO_PIXEL_HEIGHT pixels: one
    # block that splits like koshi panes. A vertical cut at column 9 splits it into
    # a left and a right pane. A cut at row 4 splits the right pane into a top and
    # a bottom pane. A cut at row 7 splits that bottom pane again.
    #
    # Each text row shows 2 pixel rows with the upper and lower half blocks, so a
    # cut is one pixel thin in both directions. Two pixels in one text row never
    # have two different colors: every color border is a cut row or the cut
    # column.
    #
    # Pixel colors are numbers: 0 empty, 1 hover border (#af5fff), 2 ramp start
    # (#d0a5ff), 3 ramp end (#7dbcff), 4 accent (#f5c2ff), 5 focused border
    # (#00afd7). The whole block is hover border. After the vertical cut, the left
    # pane is ramp start and the right pane ramp end. After the cut at row 4, the
    # top right pane is accent. After the cut at row 7, the bottom right pane is
    # focused border.
    $LOGO_PIXEL_WIDTH = 20
    $LOGO_PIXEL_HEIGHT = 10
    $LOGO_TEXT_ROW_COUNT = 5
    $LOGO_VERTICAL_CUT_COLUMN = 9
    $LOGO_RIGHT_CUT_ROW = 4
    $LOGO_LOWER_CUT_ROW = 7
    $logo_colors = @("", $hover_border_color, $ramp_start_color, $ramp_end_color, $accent_color, $focused_border_color)

    # The logo state that draw_logo_frame draws.
    # revealed_row_count: pixel rows shown, from the top.
    # vertical_cut_length: pixels of the vertical cut, from the top.
    # right_cut_length, lower_cut_length: pixels of each right-side cut, from the
    # left edge of the right pane.
    # split_count: 0 to 3, the cuts that have finished.
    # is_monochrome: every pixel draws in the default text color.
    # is_drawn: a frame is on the screen, and the next one draws over it.
    $logo_animation = @{
        revealed_row_count = 0
        vertical_cut_length = 0
        right_cut_length = 0
        lower_cut_length = 0
        split_count = 0
        is_monochrome = $false
        is_drawn = $false
    }

    # Draws the logo in its current state, indented by 2 columns. Every frame after
    # the first draws over the one before.
    function draw_logo_frame {
        $pixel_colors = New-Object 'int[,]' $LOGO_PIXEL_HEIGHT, $LOGO_PIXEL_WIDTH
        for ($pixel_row = 0; $pixel_row -lt $logo_animation.revealed_row_count; $pixel_row++) {
            for ($pixel_column = 0; $pixel_column -lt $LOGO_PIXEL_WIDTH; $pixel_column++) {
                $right_pane_column = $pixel_column - $LOGO_VERTICAL_CUT_COLUMN - 1
                if ($pixel_column -eq $LOGO_VERTICAL_CUT_COLUMN -and $pixel_row -lt $logo_animation.vertical_cut_length) {
                    continue
                }
                if ($right_pane_column -ge 0 -and $pixel_row -eq $LOGO_RIGHT_CUT_ROW -and $right_pane_column -lt $logo_animation.right_cut_length) {
                    continue
                }
                if ($right_pane_column -ge 0 -and $pixel_row -eq $LOGO_LOWER_CUT_ROW -and $right_pane_column -lt $logo_animation.lower_cut_length) {
                    continue
                }
                if ($logo_animation.split_count -eq 0) {
                    $pixel_color = 1
                } elseif ($right_pane_column -lt 0) {
                    $pixel_color = 2
                } elseif ($logo_animation.split_count -ge 2 -and $pixel_row -lt $LOGO_RIGHT_CUT_ROW) {
                    $pixel_color = 4
                } elseif ($logo_animation.split_count -ge 3 -and $pixel_row -gt $LOGO_LOWER_CUT_ROW) {
                    $pixel_color = 5
                } else {
                    $pixel_color = 3
                }
                $pixel_colors[$pixel_row, $pixel_column] = $pixel_color
            }
        }

        $colors = $logo_colors
        if ($logo_animation.is_monochrome) {
            $colors = @("", "", "", "", "", "")
        }
        $frame = New-Object System.Text.StringBuilder
        if ($logo_animation.is_drawn) {
            [void]$frame.Append("${escape}[${LOGO_TEXT_ROW_COUNT}A")
        }
        for ($text_row_index = 0; $text_row_index -lt $LOGO_TEXT_ROW_COUNT; $text_row_index++) {
            [void]$frame.Append("${line_start}  ")
            for ($pixel_column = 0; $pixel_column -lt $LOGO_PIXEL_WIDTH; $pixel_column++) {
                $top_color = $pixel_colors[($text_row_index * 2), $pixel_column]
                $bottom_color = $pixel_colors[($text_row_index * 2 + 1), $pixel_column]
                if ($top_color -eq 0 -and $bottom_color -eq 0) {
                    [void]$frame.Append(" ")
                } elseif ($bottom_color -eq 0) {
                    [void]$frame.Append($colors[$top_color] + $upper_half_block + $reset_style)
                } elseif ($top_color -eq 0) {
                    [void]$frame.Append($colors[$bottom_color] + $lower_half_block + $reset_style)
                } else {
                    [void]$frame.Append($colors[$top_color] + $full_block + $reset_style)
                }
            }
            [void]$frame.Append($newline)
        }
        write_text $frame.ToString()
        $logo_animation.is_drawn = $true
    }

    # Draws the logo with terminal output: the block fills from the top, the
    # vertical cut runs down, the cut at row 4 runs right, and the cut at row 7
    # runs right. Each finished cut recolors the panes, and the finished logo turns
    # to the default text color. Without terminal output, draws nothing.
    function show_logo {
        if (-not $is_terminal_output) {
            return
        }
        $right_pane_width = $LOGO_PIXEL_WIDTH - $LOGO_VERTICAL_CUT_COLUMN - 1
        write_text $newline
        hide_cursor
        while ($logo_animation.revealed_row_count -lt $LOGO_PIXEL_HEIGHT) {
            $logo_animation.revealed_row_count++
            draw_logo_frame
            Start-Sleep -Milliseconds 30
        }
        Start-Sleep -Milliseconds 200
        while ($logo_animation.vertical_cut_length -lt $LOGO_PIXEL_HEIGHT) {
            $logo_animation.vertical_cut_length++
            draw_logo_frame
            Start-Sleep -Milliseconds 30
        }
        $logo_animation.split_count = 1
        draw_logo_frame
        Start-Sleep -Milliseconds 200
        while ($logo_animation.right_cut_length -lt $right_pane_width) {
            $logo_animation.right_cut_length++
            draw_logo_frame
            Start-Sleep -Milliseconds 25
        }
        $logo_animation.split_count = 2
        draw_logo_frame
        Start-Sleep -Milliseconds 200
        while ($logo_animation.lower_cut_length -lt $right_pane_width) {
            $logo_animation.lower_cut_length++
            draw_logo_frame
            Start-Sleep -Milliseconds 25
        }
        $logo_animation.split_count = 3
        draw_logo_frame
        Start-Sleep -Milliseconds 450
        $logo_animation.is_monochrome = $true
        draw_logo_frame
        Start-Sleep -Milliseconds 200
        show_cursor
    }

    function show_title {
        write_text "${newline}  ${bold}koshi installer${reset_style}${newline}"
        write_text "  ${dim}Split panes and tabs in one terminal window${reset_style}${newline}${newline}"
    }

    # -- Menu -----------------------------------------------------------------

    # The menu options. Each has a key, a label, and an action. The action "none"
    # ends the script with nothing changed.
    $action_menu = @{
        options = New-Object System.Collections.ArrayList
        default_index = 0
        selected_index = 0
    }

    function add_menu_option([string]$key, [string]$label, [string]$action) {
        [void]$action_menu.options.Add(@{ key = $key; label = $label; action = $action })
    }

    # Draws the menu options. The selected option has the pointer and bold text;
    # the default option ends with "(default)". is_redraw first moves the cursor up
    # over the options drawn before.
    function draw_menu([bool]$is_redraw) {
        if ($is_redraw) {
            write_text "${escape}[$($action_menu.options.Count)A"
        }
        for ($option_index = 0; $option_index -lt $action_menu.options.Count; $option_index++) {
            $option = $action_menu.options[$option_index]
            if ($option_index -eq $action_menu.selected_index) {
                $line = "${accent_color}${menu_pointer}${reset_style} ${bold}$($option.key)  $($option.label)${reset_style}"
            } else {
                $line = "  ${dim}$($option.key)  $($option.label)${reset_style}"
            }
            if ($option_index -eq $action_menu.default_index) {
                $line += " ${dim}(default)${reset_style}"
            }
            write_text "${line_start}  ${line}${newline}"
        }
    }

    # Reads one key and returns "up" (Up arrow, k), "down" (Down arrow, j),
    # "enter" (Enter, Space), "cancel" (Esc), or the typed character in lower case.
    function read_menu_key {
        $key_info = [Console]::ReadKey($true)
        switch ($key_info.Key) {
            "UpArrow" { return "up" }
            "DownArrow" { return "down" }
            "Enter" { return "enter" }
            "Spacebar" { return "enter" }
            "Escape" { return "cancel" }
        }
        $typed_character = ([string]$key_info.KeyChar).ToLowerInvariant()
        if ($typed_character -eq "k") {
            return "up"
        }
        if ($typed_character -eq "j") {
            return "down"
        }
        return $typed_character
    }

    # Discards the keys typed that no read has taken yet.
    function discard_typed_keys {
        while ([Console]::KeyAvailable) {
            [void][Console]::ReadKey($true)
        }
    }

    # Returns the action the user picks. Up and Down move the pointer, Enter picks
    # the option under it, an option's key picks that option, and Esc picks
    # "none". Without key input, the default option is picked and a line says so.
    function choose_menu_action {
        $action_menu.selected_index = $action_menu.default_index
        if ($can_read_keys) {
            discard_typed_keys
        }
        write_text "  ${bold}Choose an action${reset_style}"
        if (-not $can_read_keys) {
            write_text "${newline}${newline}"
            draw_menu $false
            write_text "${newline}  No terminal to read a key from; choosing: $($action_menu.options[$action_menu.selected_index].label)${newline}${newline}"
            return $action_menu.options[$action_menu.selected_index].action
        }
        write_text "  ${dim}${menu_hint}${reset_style}${newline}${newline}"

        hide_cursor
        draw_menu $false
        $option_count = $action_menu.options.Count
        $is_picked = $false
        while (-not $is_picked) {
            $menu_key = read_menu_key
            if ($menu_key -eq "up") {
                $action_menu.selected_index = ($action_menu.selected_index + $option_count - 1) % $option_count
            } elseif ($menu_key -eq "down") {
                $action_menu.selected_index = ($action_menu.selected_index + 1) % $option_count
            } elseif ($menu_key -eq "enter") {
                $is_picked = $true
            } elseif ($menu_key -eq "cancel") {
                for ($option_index = 0; $option_index -lt $option_count; $option_index++) {
                    if ($action_menu.options[$option_index].action -eq "none") {
                        $action_menu.selected_index = $option_index
                    }
                }
                $is_picked = $true
            } else {
                for ($option_index = 0; $option_index -lt $option_count; $option_index++) {
                    if ($action_menu.options[$option_index].key -eq $menu_key) {
                        $action_menu.selected_index = $option_index
                        $is_picked = $true
                    }
                }
            }
            draw_menu $true
        }
        write_text $newline
        show_cursor
        return $action_menu.options[$action_menu.selected_index].action
    }

    # Asks "Start koshi now? [Y/n]" when keys can be read. Enter, Space, or y runs
    # koshi_path in this console and returns when it ends. n or Esc returns.
    function offer_to_start_koshi([string]$koshi_path) {
        if (-not $can_read_keys) {
            return
        }
        discard_typed_keys
        write_text "${newline}  ${bold}Start koshi now?${reset_style} ${dim}[Y/n]${reset_style} "
        while ($true) {
            $menu_key = read_menu_key
            if ($menu_key -eq "enter" -or $menu_key -eq "y") {
                write_text "y${newline}${newline}"
                & $koshi_path
                return
            }
            if ($menu_key -eq "n" -or $menu_key -eq "cancel") {
                write_text "n${newline}"
                return
            }
        }
    }

    # -- Progress line -------------------------------------------------------------

    $progress_line = @{
        bar_width_cells = $PROGRESS_BAR_WIDTH_CELLS
        label_width_columns = 0
    }

    # Fits the progress line into the console window width, less 1. The line is
    # "  ", the spinner, " ", the bar, " ", the title, " ", and the label. The label
    # gets up to 20 columns, the bar the rest, from
    # MINIMUM_PROGRESS_BAR_WIDTH_CELLS to PROGRESS_BAR_WIDTH_CELLS cells, and the
    # label then gets what the bar leaves. Example: 80 columns and the title
    # "Downloading" give a bar of 28 cells and a label of 34 columns.
    function compute_progress_line_widths([string]$title) {
        $free_column_count = [Console]::WindowWidth - 1 - 6 - $title.Length
        $progress_line.bar_width_cells = [Math]::Min($PROGRESS_BAR_WIDTH_CELLS, [Math]::Max($MINIMUM_PROGRESS_BAR_WIDTH_CELLS, $free_column_count - 20))
        $progress_line.label_width_columns = [Math]::Max(0, $free_column_count - $progress_line.bar_width_cells)
    }

    # Draws the progress line: a spinner frame, the bar, the title in bold, and the
    # label cut to label_width_columns. With fraction_permille 0 to 1000,
    # the bar fills from the left to that fraction, in the theme ramp from ramp
    # start (#d0a5ff) to ramp end (#7dbcff). With -1, a run of 8 filled cells
    # sweeps across the bar, one cell per step.
    function draw_progress_line([int]$step, [string]$title, [string]$label, [int]$fraction_permille) {
        $bar_width = $progress_line.bar_width_cells
        $bar = New-Object System.Text.StringBuilder
        for ($cell_index = 0; $cell_index -lt $bar_width; $cell_index++) {
            if ($fraction_permille -ge 0) {
                $is_filled = $cell_index -lt [Math]::Floor($fraction_permille * $bar_width / 1000)
            } else {
                $sweep_distance = ($step % ($bar_width + 8)) - $cell_index
                $is_filled = $sweep_distance -ge 0 -and $sweep_distance -lt 8
            }
            if ($is_filled) {
                $ramp_position = $cell_index / ($bar_width - 1)
                $cell_color = format_color_escape ([int](208 - 83 * $ramp_position)) ([int](165 + 23 * $ramp_position)) 255
                [void]$bar.Append($reset_style + $cell_color + $full_block)
            } else {
                [void]$bar.Append($reset_style + $dim + $light_shade)
            }
        }
        if ($label.Length -gt $progress_line.label_width_columns) {
            $label = $label.Substring(0, $progress_line.label_width_columns)
        }
        $spinner_frame = $spinner_frames[$step % $spinner_frames.Count]
        write_text "${line_start}  ${ramp_start_color}${spinner_frame}${reset_style} $($bar.ToString())${reset_style} ${bold}${title}${reset_style} ${label}"
    }

    # Returns the byte count in mebibytes with one decimal, rounded down: 4404019
    # gives "4.2".
    function format_megabytes([long]$byte_count) {
        $whole_megabytes = [Math]::Floor($byte_count / 1048576)
        $tenth_megabytes = [Math]::Floor(($byte_count % 1048576) * 10 / 1048576)
        return "${whole_megabytes}.${tenth_megabytes}"
    }

    # Downloads url to archive_path. With terminal output, the progress line shows
    # the bytes so far against the Content-Length, or sweeps when the response has
    # none, and redraws every 80 ms while bytes arrive and while they do not. A
    # failed request, a status other than 2xx, or a body shorter or longer than
    # its Content-Length stops the installation.
    function download_release_archive([string]$url, [string]$archive_path) {
        Add-Type -AssemblyName System.Net.Http
        $title = "Downloading"
        if ($is_terminal_output) {
            compute_progress_line_widths $title
            hide_cursor
        } else {
            write_text "  ${title}...${newline}"
        }

        # The request has no time limit: a stalled download waits until Ctrl+C
        # stops the script.
        $http_client = New-Object System.Net.Http.HttpClient
        $http_client.Timeout = [System.Threading.Timeout]::InfiniteTimeSpan
        $response = $null
        $response_stream = $null
        $archive_stream = $null
        $download_error = $null
        try {
            try {
                $response = $http_client.GetAsync($url, [System.Net.Http.HttpCompletionOption]::ResponseHeadersRead).GetAwaiter().GetResult()
            } catch {
                $download_error = $_.Exception.GetBaseException().Message
            }
            if ($response -and -not $response.IsSuccessStatusCode) {
                $download_error = "HTTP $([int]$response.StatusCode) $($response.ReasonPhrase)"
            }
            if (-not $download_error) {
                $total_byte_count = $response.Content.Headers.ContentLength
                $response_stream = $response.Content.ReadAsStreamAsync().GetAwaiter().GetResult()
                $archive_stream = [System.IO.File]::Create($archive_path)
                $buffer = New-Object byte[] 65536
                [long]$downloaded_byte_count = 0
                $step = 0
                $redraw_stopwatch = [System.Diagnostics.Stopwatch]::StartNew()
                while ($true) {
                    $read_task = $response_stream.ReadAsync($buffer, 0, $buffer.Length)
                    $is_read_done = $false
                    while (-not $is_read_done) {
                        try {
                            $is_read_done = $read_task.Wait(80)
                        } catch {
                            $download_error = $_.Exception.GetBaseException().Message
                            $is_read_done = $true
                        }
                        if ($is_terminal_output -and ($is_read_done -eq $false -or $redraw_stopwatch.ElapsedMilliseconds -ge 80)) {
                            $redraw_stopwatch.Restart()
                            $downloaded_megabytes = format_megabytes $downloaded_byte_count
                            if ($total_byte_count -gt 0) {
                                $fraction_permille = [int][Math]::Min(1000, [Math]::Floor($downloaded_byte_count * 1000 / $total_byte_count))
                                $total_megabytes = format_megabytes $total_byte_count
                                $label = "${downloaded_megabytes} / ${total_megabytes} MB  $([Math]::Floor($fraction_permille / 10))%"
                            } else {
                                $fraction_permille = -1
                                $label = "${downloaded_megabytes} MB"
                            }
                            draw_progress_line $step $title $label $fraction_permille
                            $step++
                        }
                    }
                    if ($download_error) {
                        break
                    }
                    $read_byte_count = $read_task.Result
                    if ($read_byte_count -eq 0) {
                        break
                    }
                    $archive_stream.Write($buffer, 0, $read_byte_count)
                    $downloaded_byte_count += $read_byte_count
                }
                if (-not $download_error -and $total_byte_count -gt 0 -and $downloaded_byte_count -ne $total_byte_count) {
                    $download_error = "The server sent $downloaded_byte_count of $total_byte_count bytes."
                }
            }
        } finally {
            if ($archive_stream) { $archive_stream.Dispose() }
            if ($response_stream) { $response_stream.Dispose() }
            if ($response) { $response.Dispose() }
            $http_client.Dispose()
            write_text $line_start
            show_cursor
        }
        if ($download_error) {
            stop_installation "Download failed: ${url}" $download_error
        }
    }

    # Returns the body of url as text. A failed request or a status other than
    # 2xx stops the installation. The request has no time limit: a stalled
    # download waits until Ctrl+C stops the script.
    function download_release_checksums_text([string]$url) {
        Add-Type -AssemblyName System.Net.Http
        $http_client = New-Object System.Net.Http.HttpClient
        $http_client.Timeout = [System.Threading.Timeout]::InfiniteTimeSpan
        $response = $null
        $checksums_text = $null
        $download_error = $null
        try {
            $response = $http_client.GetAsync($url).GetAwaiter().GetResult()
            if ($response.IsSuccessStatusCode) {
                $checksums_text = $response.Content.ReadAsStringAsync().GetAwaiter().GetResult()
            } else {
                $download_error = "HTTP $([int]$response.StatusCode) $($response.ReasonPhrase)"
            }
        } catch {
            $download_error = $_.Exception.GetBaseException().Message
        } finally {
            if ($response) { $response.Dispose() }
            $http_client.Dispose()
        }
        if ($download_error) {
            stop_installation "Download failed: ${url}" $download_error
        }
        return $checksums_text
    }

    # Returns the SHA-256 checksum, in lowercase, of the row of checksums_text
    # that names archive_file_name. A row is "<checksum> <file name>" with blanks
    # between, as "shasum -a 256" writes it. No row, more than one row, a row with
    # a third field, or a checksum that is not 64 hex digits stops the
    # installation. Example: a row of 64 hex digits "AB12...EF" and
    # koshi-v0.6.0-windows-amd64.zip gives "ab12...ef".
    function find_release_archive_checksum([string]$checksums_text, [string]$archive_file_name) {
        $matching_checksum = $null
        foreach ($checksum_line in ($checksums_text -split "`n")) {
            $checksum_fields = @($checksum_line.Trim() -split '\s+')
            if ($checksum_fields.Count -lt 2 -or $checksum_fields[1] -cne $archive_file_name) {
                continue
            }
            if ($checksum_fields.Count -ne 2) {
                stop_installation "checksums.txt has a malformed row for release archive $archive_file_name"
            }
            if ($checksum_fields[0] -notmatch '^[0-9A-Fa-f]{64}$') {
                stop_installation "checksums.txt has an invalid SHA-256 checksum for release archive $archive_file_name"
            }
            if ($matching_checksum) {
                stop_installation "checksums.txt has multiple rows for release archive $archive_file_name"
            }
            $matching_checksum = $checksum_fields[0].ToLowerInvariant()
        }
        if (-not $matching_checksum) {
            stop_installation "checksums.txt has no row for release archive $archive_file_name"
        }
        return $matching_checksum
    }

    # Prints a line that names the koshi.exe that PATH finds, when it is not
    # koshi_path. Otherwise prints how to run koshi.
    function print_path_check([string]$koshi_path) {
        $path_command = Get-Command koshi -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($path_command -and $path_command.Source -eq $koshi_path) {
            write_text "  Run it with: ${bold}koshi${reset_style}${newline}"
        } elseif ($path_command) {
            print_warning "The PATH finds another koshi first: $($path_command.Source)"
            print_warning "Put $(Split-Path $koshi_path) before it in PATH, or run: ${koshi_path}"
        } else {
            print_warning "$(Split-Path $koshi_path) is not on PATH in this session. Run: ${koshi_path}"
        }
    }

    # -- Install --------------------------------------------------------------

    # Installation paths. The new koshi.exe waits beside the installed one as
    # koshi-staged-<process id of this run>.exe until it replaces it. The finally
    # block in install_koshi removes that copy when the install stops before then.
    $installation_directory = Join-Path $env:LOCALAPPDATA "koshi"
    $binary_path = Join-Path $installation_directory "koshi.exe"
    $staged_binary_path = Join-Path $installation_directory "koshi-staged-$PID.exe"
    $install_lock_path = Join-Path $installation_directory "koshi.lock"

    function install_koshi([string]$architecture_slug) {
        # Construct download URL
        # Naming convention: koshi-v{version}-windows-{arch}.zip
        $archive_file_name = "koshi-v$release_version_number-windows-$architecture_slug.zip"
        $release_archive_url = "https://github.com/gohyuhan/koshi/releases/download/$release_version/$archive_file_name"
        $checksums_url = "https://github.com/gohyuhan/koshi/releases/download/$release_version/checksums.txt"
        print_note "From $release_archive_url"

        # Staging paths. Both names hold the process id of this run. The finally
        # block at the end removes both when the install succeeds, fails, or is
        # stopped.
        $staging_directory = [System.IO.Path]::GetTempPath()
        $archive_path = Join-Path $staging_directory "koshi-$PID-$archive_file_name"
        $extraction_directory = Join-Path $staging_directory "koshi-extract-$PID"

        $install_lock = $null
        $backup_path = $null
        try {
            # Read the archive's checksum from the release's checksums.txt, then
            # download the archive and check its SHA-256 checksum before anything
            # in it is extracted or run.
            $release_archive_checksum = find_release_archive_checksum (download_release_checksums_text $checksums_url) $archive_file_name
            download_release_archive $release_archive_url $archive_path
            print_step_done "Downloaded $archive_file_name ${dim}($(format_megabytes (Get-Item $archive_path).Length) MB)${reset_style}"
            $computed_archive_checksum = (Get-FileHash -Algorithm SHA256 -LiteralPath $archive_path).Hash.ToLowerInvariant()
            if ($computed_archive_checksum -ne $release_archive_checksum) {
                stop_installation "$archive_file_name does not match checksums.txt: expected $release_archive_checksum, computed $computed_archive_checksum"
            }
            print_step_done "Checked $archive_file_name against checksums.txt"

            if (-not (Test-Path $installation_directory)) {
                New-Item -ItemType Directory -Path $installation_directory | Out-Null
            }

            # Extract to a staging directory. Only koshi.exe moves from there to the
            # install root, wherever the archive nests it.
            if (Test-Path $extraction_directory) { Remove-Item $extraction_directory -Recurse -Force }
            Expand-Archive -Path $archive_path -DestinationPath $extraction_directory -Force

            # Place the binary at the install root, wherever it landed in the archive.
            $binary_file = Get-ChildItem -Path $extraction_directory -Filter "koshi.exe" -Recurse | Select-Object -First 1
            if (-not $binary_file) {
                stop_installation "Binary 'koshi.exe' not found in extracted files."
            }
            print_step_done "Extracted koshi.exe"

            # Move the new koshi.exe to $staged_binary_path, replacing a copy that an
            # earlier run with the same process id left there, write it through to
            # the disk, and run it with --version. A first output line other than
            # "koshi <release version number>" stops the install, and the installed
            # koshi.exe stays as it was.
            Move-Item -Force $binary_file.FullName $staged_binary_path
            $staged_binary_stream = [System.IO.File]::Open($staged_binary_path, [System.IO.FileMode]::Open, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::ReadWrite)
            try { $staged_binary_stream.Flush($true) } finally { $staged_binary_stream.Dispose() }
            $new_version_line = & $staged_binary_path --version | Select-Object -First 1
            if ("$new_version_line" -ne "koshi $release_version_number") {
                Write-Error "The new koshi printed '$new_version_line' for --version, not 'koshi $release_version_number'"
            }
            print_step_done "Checked the new koshi: it prints koshi $release_version_number"

            # Take the install lock: an exclusive lock on byte 0 of koshi.lock beside
            # koshi.exe. koshi update and the backup removal at each launch of a
            # koshi newer than 0.5.0 lock the same file. While another process holds
            # the lock, the lock is tried again every 200 ms. The finally block at
            # the end releases it.
            try {
                $install_lock = [System.IO.File]::Open($install_lock_path, [System.IO.FileMode]::OpenOrCreate, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::ReadWrite)
            } catch {
                stop_installation "Failed to open ${install_lock_path}" "$_"
            }
            $is_wait_announced = $false
            while ($true) {
                try {
                    $install_lock.Lock(0, 1)
                    break
                } catch [System.IO.IOException] {
                    # HResult -2147024863 is 0x80070021, ERROR_LOCK_VIOLATION:
                    # another process holds the lock. Every other failure stops the
                    # install.
                    if ($_.Exception.GetBaseException().HResult -ne -2147024863) {
                        stop_installation "Failed to lock ${install_lock_path}" "$_"
                    }
                    if (-not $is_wait_announced) {
                        print_warning "Waiting while another koshi install holds $install_lock_path"
                        $is_wait_announced = $true
                    }
                    Start-Sleep -Milliseconds 200
                }
            }

            # Rename the installed koshi.exe to the first backup name where no file
            # is left: koshi.old, then koshi.1.old, koshi.2.old, and so on. A file at
            # a backup name is removed first. A file that cannot be removed, such as
            # a backup that a running koshi runs from, passes the search to the next
            # name. Then the new koshi.exe moves into place.
            try {
                if (Test-Path $binary_path) {
                    $backup_index = 0
                    while ($true) {
                        if ($backup_index -eq 0) {
                            $backup_name = "koshi.old"
                        } else {
                            $backup_name = "koshi.$backup_index.old"
                        }
                        $backup_path = Join-Path $installation_directory $backup_name
                        if (Test-Path $backup_path -PathType Leaf) {
                            Remove-Item $backup_path -Force -ErrorAction SilentlyContinue
                        }
                        if (-not (Test-Path $backup_path)) {
                            break
                        }
                        $backup_index++
                    }
                    Move-Item $binary_path $backup_path
                }
                Move-Item $staged_binary_path $binary_path
            } catch {
                stop_installation "Failed to install koshi.exe" "$_"
            }

            # Remove every backup that no running koshi runs from.
            Get-ChildItem -Path $installation_directory -File |
                Where-Object { $_.Name -cmatch '^koshi(\.[0-9]+)?\.old$' } |
                Remove-Item -Force -ErrorAction SilentlyContinue

            print_step_done "Installed to $binary_path"

            # Add to PATH, unless an entry of the user PATH names the installation
            # directory, with or without a trailing backslash.
            $user_path = [Environment]::GetEnvironmentVariable("Path", [EnvironmentVariableTarget]::User)
            $user_path_entries = "$user_path" -split ";"
            if (($user_path_entries -notcontains $installation_directory) -and ($user_path_entries -notcontains "$installation_directory\")) {
                $updated_user_path = "$user_path;$installation_directory"
                [Environment]::SetEnvironmentVariable("Path", $updated_user_path, [EnvironmentVariableTarget]::User)
                $env:Path = "$env:Path;$installation_directory" # Update current session
                print_step_done "Added $installation_directory to the user PATH"
                print_warning "Other open terminals see the new PATH after they restart."
            }
        } finally {
            # A koshi.exe that was renamed to a backup, with no new koshi.exe in its
            # place, is renamed back.
            if ($backup_path -and -not (Test-Path $binary_path) -and (Test-Path $backup_path)) {
                Move-Item $backup_path $binary_path -ErrorAction SilentlyContinue
            }
            # Closing koshi.lock releases the install lock.
            if ($install_lock) {
                $install_lock.Dispose()
            }
            Remove-Item $staged_binary_path -ErrorAction SilentlyContinue
            Remove-Item $archive_path -ErrorAction SilentlyContinue
            Remove-Item $extraction_directory -Recurse -Force -ErrorAction SilentlyContinue
        }
    }

    # -- Start ----------------------------------------------------------------

    # With terminal output, the console output encoding is UTF-8 while the script
    # runs, and goes back to the encoding it had when the script ends.
    $original_output_encoding = $null
    $is_koshi_installed = $false
    try {
        if ($is_terminal_output) {
            $original_output_encoding = [Console]::OutputEncoding
            [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false
        }

        # Detect architecture
        if ($env:PROCESSOR_ARCHITECTURE -eq "AMD64") {
            $architecture_slug = "amd64"
        } elseif ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") {
            $architecture_slug = "arm64"
        } else {
            stop_installation "Unsupported architecture: $env:PROCESSOR_ARCHITECTURE"
        }

        show_logo
        show_title
        print_note "koshi $release_version_number for windows-$architecture_slug"
        write_text $newline

        $path_command = Get-Command koshi -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
        if (Test-Path $binary_path -PathType Leaf) {
            $installed_version_line = $null
            try {
                $installed_version_line = & $binary_path --version | Select-Object -First 1
            } catch {
                $installed_version_line = $null
            }
            if (-not $installed_version_line) {
                $installed_version_line = "koshi"
            }
            write_text "  $installed_version_line is installed at $binary_path${newline}${newline}"
            if ("$installed_version_line" -eq "koshi $release_version_number") {
                add_menu_option "y" "Reinstall koshi $release_version_number" "install"
            } else {
                add_menu_option "y" "Install koshi $release_version_number in its place" "install"
            }
        } elseif ($path_command) {
            write_text "  Another koshi is on PATH: $($path_command.Source)${newline}"
            write_text "  koshi $release_version_number installs to $binary_path beside it.${newline}"
            write_text "  The one that comes first on PATH runs as koshi.${newline}${newline}"
            add_menu_option "y" "Install koshi $release_version_number beside it" "install"
        } else {
            add_menu_option "y" "Install koshi $release_version_number" "install"
        }
        add_menu_option "n" "Do nothing" "none"
        $chosen_menu_action = choose_menu_action

        if ($chosen_menu_action -eq "none") {
            write_text "  Nothing changed.${newline}"
        } else {
            install_koshi $architecture_slug
            $is_koshi_installed = $true
            write_text "${newline}  ${bold}koshi $release_version_number is installed.${reset_style}${newline}"
            print_path_check $binary_path
        }
    } catch {
        # Every error that stops the script prints as the cross mark and its
        # first message line, with the other lines below it. The script then
        # stops with the error "koshi was not installed.".
        $failure_lines = "$($_.Exception.Message)" -split "\r?\n"
        write_text "${line_start}  ${error_color}${cross_mark} $($failure_lines[0])${reset_style}${newline}"
        foreach ($detail_line in ($failure_lines | Select-Object -Skip 1)) {
            write_text "    ${detail_line}${newline}"
        }
        throw "koshi was not installed."
    } finally {
        write_text $line_start
        show_cursor
        if ($original_output_encoding) {
            [Console]::OutputEncoding = $original_output_encoding
        }
    }

    if ($is_koshi_installed) {
        offer_to_start_koshi $binary_path
    }
}
