//! Ghostty AppleScript sources. Every dynamic value arrives through `on run argv`.
//!
//! Each script addresses terminals by the exact ID it was given. None of them
//! falls back to "the front window" or "the first terminal": a stale ID is an
//! error the caller reports, never a reason to act on some other pane.
//!
//! An ID from `argv` is only ever compared, never used to build a reference.
//! Ghostty writes its IDs in upper case and resolves `terminal id "…"` by exact
//! text, while a comparison in AppleScript ignores case. So every script finds
//! the terminal first and then works with the ID Ghostty itself reported.

/// List the ID and tty of each pane in the sidebar's own tab.
pub const INVENTORY_SCRIPT: &str = r#"on run argv
    set sidebarTty to item 1 of argv
    tell application "Ghostty"
        if not running then error "Ghostty is not running"
        repeat with w in windows
            repeat with tb in tabs of w
                set foundSidebar to false
                set out to ""
                set paneIds to id of terminals of tb
                repeat with oneId in paneIds
                    try
                        set paneId to oneId as text
                        set paneTty to tty of terminal id paneId as text
                        set out to out & paneId & (character id 9) & paneTty & linefeed
                        if paneTty is sidebarTty then set foundSidebar to true
                    end try
                end repeat
                if foundSidebar then return out
            end repeat
        end repeat
        return ""
    end tell
end run"#;

pub const FOCUS_SCRIPT: &str = r#"on run argv
    set targetId to item 1 of argv
    tell application "Ghostty"
        if not running then error "Ghostty is not running"
        set winId to ""
        set tabId to ""
        set trmId to ""
        repeat with w in windows
            repeat with tb in tabs of w
                repeat with trm in terminals of tb
                    if (id of trm as text) is targetId then
                        set winId to (id of w as text)
                        set tabId to (id of tb as text)
                        set trmId to (id of trm as text)
                        exit repeat
                    end if
                end repeat
                if trmId is not "" then exit repeat
            end repeat
            if trmId is not "" then exit repeat
        end repeat
        if trmId is "" then error "Terminal is no longer open in Ghostty"
        activate
        activate window (window id winId)
        select tab (tab id tabId of window id winId)
        focus (terminal id trmId)
        return trmId
    end tell
end run"#;

pub const TITLE_SCRIPT: &str = r#"on run argv
    set targetId to item 1 of argv
    set newTitle to item 2 of argv
    tell application "Ghostty"
        if not running then error "Ghostty is not running"
        set trmId to ""
        repeat with w in windows
            repeat with tb in tabs of w
                repeat with trm in terminals of tb
                    if (id of trm as text) is targetId then
                        set trmId to (id of trm as text)
                        exit repeat
                    end if
                end repeat
                if trmId is not "" then exit repeat
            end repeat
            if trmId is not "" then exit repeat
        end repeat
        if trmId is "" then error "Terminal is no longer open in Ghostty"
        set name override of (terminal id trmId) to newTitle
        return trmId
    end tell
end run"#;

pub const CLOSE_SCRIPT: &str = r#"on run argv
    set targetId to item 1 of argv
    tell application "Ghostty"
        if not running then error "Ghostty is not running"
        repeat with w in windows
            repeat with tb in tabs of w
                repeat with trm in terminals of tb
                    if (id of trm as text) is targetId then
                        close trm
                        return targetId
                    end if
                end repeat
            end repeat
        end repeat
        return ""
    end tell
end run"#;

/// Arguments: sidebar id, sidebar title, rows, columns, the number of stale
/// panes, that many pane ids, then `cwd title command` per cell in row-major
/// order. A cell with an empty command ends its row.
///
/// Only the listed stale panes are closed. Other panes in the tab are left alone.
pub const GRID_SCRIPT: &str = r#"on run argv
    set sideId to item 1 of argv
    set sideTitle to item 2 of argv
    set rowCount to (item 3 of argv) as integer
    set colCount to (item 4 of argv) as integer
    set staleCount to (item 5 of argv) as integer
    set cellBase to 5 + staleCount
    tell application "Ghostty"
        if not running then error "Ghostty is not running"
        if sideId is "" then error "The sidebar terminal is unknown"
        set winId to ""
        set tabId to ""
        repeat with w in windows
            repeat with tb in tabs of w
                repeat with trm in terminals of tb
                    if (id of trm as text) is sideId then
                        set winId to (id of w as text)
                        set tabId to (id of tb as text)
                        set sideId to (id of trm as text)
                        exit repeat
                    end if
                end repeat
                if tabId is not "" then exit repeat
            end repeat
            if tabId is not "" then exit repeat
        end repeat
        if tabId is "" then error "The sidebar terminal is no longer open in Ghostty"
        activate
        activate window (window id winId)
        select tab (tab id tabId of window id winId)
        repeat with i from 1 to staleCount
            set staleId to (item (5 + i) of argv) as text
            if staleId is not sideId then
                set foundId to ""
                repeat with trm in terminals
                    if (id of trm as text) is staleId then
                        set foundId to (id of trm as text)
                        exit repeat
                    end if
                end repeat
                if foundId is not "" then
                    try
                        close (terminal id foundId)
                    end try
                end if
            end if
        end repeat
        if sideTitle is not "" then
            set name override of (terminal id sideId) to sideTitle
        end if
        set rowFirstIds to {}
        repeat with r from 1 to rowCount
            set cellIdx to ((r - 1) * colCount) + 1
            set baseIdx to cellBase + ((cellIdx - 1) * 3)
            set cCwd to item (baseIdx + 1) of argv
            set cTitle to item (baseIdx + 2) of argv
            set cCmd to item (baseIdx + 3) of argv
            if cCmd is "" then exit repeat
            set cfg to new surface configuration
            if cCwd is not "" then
                set initial working directory of cfg to cCwd
            end if
            set command of cfg to cCmd
            if r is 1 then
                set newTrm to split (terminal id sideId) direction right with configuration cfg
            else
                set prevRowId to item (r - 1) of rowFirstIds
                set newTrm to split (terminal id prevRowId) direction down with configuration cfg
            end if
            if cTitle is not "" then
                set name override of newTrm to cTitle
            end if
            set end of rowFirstIds to (id of newTrm as text)
        end repeat
        set outLines to ""
        repeat with r from 1 to (count of rowFirstIds)
            set prevId to item r of rowFirstIds
            if outLines is "" then
                set outLines to prevId
            else
                set outLines to outLines & linefeed & prevId
            end if
            if colCount > 1 then
                repeat with c from 2 to colCount
                    set cellIdx to ((r - 1) * colCount) + c
                    set baseIdx to cellBase + ((cellIdx - 1) * 3)
                    set cCwd to item (baseIdx + 1) of argv
                    set cTitle to item (baseIdx + 2) of argv
                    set cCmd to item (baseIdx + 3) of argv
                    if cCmd is "" then exit repeat
                    set cfg to new surface configuration
                    if cCwd is not "" then
                        set initial working directory of cfg to cCwd
                    end if
                    set command of cfg to cCmd
                    set newTrm to split (terminal id prevId) direction right with configuration cfg
                    if cTitle is not "" then
                        set name override of newTrm to cTitle
                    end if
                    set prevId to (id of newTrm as text)
                    set outLines to outLines & linefeed & prevId
                end repeat
            end if
        end repeat
        if (count of rowFirstIds) > 0 then
            perform action "equalize_splits" on (terminal id (item 1 of rowFirstIds))
        end if
        focus (terminal id sideId)
        return outLines
    end tell
end run"#;

/// Arguments: a pane id, a direction (`left` or `right`), and a distance in
/// points. Moves the edge of that pane's split in that direction.
pub const RESIZE_SCRIPT: &str = r#"on run argv
    set targetId to item 1 of argv
    set direction to item 2 of argv
    set distance to (item 3 of argv) as integer
    if direction is not "left" and direction is not "right" then error "Unknown direction"
    tell application "Ghostty"
        if not running then error "Ghostty is not running"
        repeat with trm in terminals
            if (id of trm as text) is targetId then
                perform action ("resize_split:" & direction & "," & distance) on trm
                return (id of trm as text)
            end if
        end repeat
        error "Terminal is no longer open in Ghostty"
    end tell
end run"#;
