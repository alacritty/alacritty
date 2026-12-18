# Panes and windows: shortcuts

Quick reference for splitting a window into panes, switching between panes and
opening new windows. See [features.md](features.md#panes) for the full
description of panes.

## Shortcuts

| What | macOS | Linux / BSD / Windows | Action |
|---|---|---|---|
| Split, new pane on the right | <kbd>Command</kbd> <kbd>d</kbd> | <kbd>Ctrl</kbd> <kbd>Shift</kbd> <kbd>d</kbd> | `SplitRight` |
| Split, new pane below | <kbd>Command</kbd> <kbd>Shift</kbd> <kbd>d</kbd> | <kbd>Ctrl</kbd> <kbd>Shift</kbd> <kbd>e</kbd> | `SplitDown` |
| Split along the longer side | none | none | `CreateNewPane` |
| Switch to the next pane | <kbd>Command</kbd> <kbd>]</kbd> | <kbd>Ctrl</kbd> <kbd>Shift</kbd> <kbd>}</kbd> or <kbd>Ctrl</kbd> <kbd>Tab</kbd> | `FocusNextPane` |
| Switch to the previous pane | <kbd>Command</kbd> <kbd>[</kbd> | <kbd>Ctrl</kbd> <kbd>Shift</kbd> <kbd>{</kbd> or <kbd>Ctrl</kbd> <kbd>Shift</kbd> <kbd>Tab</kbd> | `FocusPreviousPane` |
| Close the focused pane | <kbd>Command</kbd> <kbd>Shift</kbd> <kbd>w</kbd> | <kbd>Ctrl</kbd> <kbd>Shift</kbd> <kbd>w</kbd> | `ClosePane` |
| New window | <kbd>Command</kbd> <kbd>n</kbd> | <kbd>Ctrl</kbd> <kbd>Shift</kbd> <kbd>n</kbd> | `CreateNewWindow` |
| Switch to the next window | <kbd>Command</kbd> <kbd>Option</kbd> <kbd>]</kbd> | <kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>]</kbd> | `FocusNextWindow` |
| Switch to the previous window | <kbd>Command</kbd> <kbd>Option</kbd> <kbd>[</kbd> | <kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>[</kbd> | `FocusPreviousWindow` |
| New tab | <kbd>Command</kbd> <kbd>t</kbd> | not available | `CreateNewTab` |

## Splitting

A split divides the focused pane in half and moves the focus to the new pane.
The new pane runs the shell from `terminal.shell` and, except on Windows,
starts in the working directory of the pane it was split from.

Nothing happens when either half would be smaller than 10 columns by 3 lines.
Make the window bigger or close a pane first.

## Switching panes

Panes can be switched with the keyboard or with the mouse. Clicking another
pane with the left mouse button focuses it. This click also works in that pane
like a normal click, but it never opens a link. The right and middle mouse
buttons and the mouse wheel do nothing on a pane that is not focused.

The focused pane is the one with the blue frame. Next and previous follow the
order in which the panes appear in the window: within every split, the pane on
the left or at the top comes before the one on the right or at the bottom.
Switching wraps around at both ends.

Example, after splitting right and then splitting the right pane down:

```text
+-------+-------+
|       |   2   |
|   1   +-------+
|       |   3   |
+-------+-------+
```

- Next pane goes 1 → 2 → 3 → 1.
- Previous pane goes 1 → 3 → 2 → 1.

Closing a pane gives its area back to the other side of its split and moves the
focus to a pane in that area. Closing the last pane closes the window.

On macOS, <kbd>Command</kbd> <kbd>Shift</kbd> <kbd>]</kbd> and <kbd>Command</kbd>
<kbd>Shift</kbd> <kbd>[</kbd> switch tabs, not panes.

## New windows

- macOS: <kbd>Command</kbd> <kbd>n</kbd>.
- Linux, BSD and Windows: <kbd>Ctrl</kbd> <kbd>Shift</kbd> <kbd>n</kbd>. This
  also works on Wayland.
- Every platform except Windows: run `alacritty msg create-window` from a
  terminal.

Every window has its own panes. Closing a window closes all of its panes.

## Switching windows

On macOS, <kbd>Command</kbd> <kbd>Option</kbd> <kbd>]</kbd> switches to the
next window and <kbd>Command</kbd> <kbd>Option</kbd> <kbd>[</kbd> to the
previous one. On Linux, BSD and Windows the keys are <kbd>Ctrl</kbd>
<kbd>Alt</kbd> <kbd>]</kbd> and <kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>[</kbd>.

Windows are ordered by the time they were created, oldest first, and switching
wraps around at both ends. Only the windows of the same Alacritty process take
part, so a window started with `SpawnNewInstance` or a second `alacritty`
command is not included. On macOS every tab counts as a window. A minimized
window is restored when it is switched to.

Switching windows does not work on Wayland, where applications are not allowed
to take the focus. <kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>]</kbd> and
<kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>[</kbd> do nothing visible there. Alacritty
still takes them, so the application in the terminal does not get them. To give
them back to the application, bind them to `ReceiveChar` (see below).

On Linux, BSD and Windows the two shortcuts need a keyboard layout that types
`]` and `[` without <kbd>AltGr</kbd>, for example US or US-International. On a
layout that types them with <kbd>AltGr</kbd>, for example German, they do not
work on Windows. On Linux and BSD they need <kbd>AltGr</kbd> as a fourth key.
Bind the two actions to other keys then (see below). On Windows, use the left
<kbd>Alt</kbd> key with <kbd>Ctrl</kbd>, because the right <kbd>Alt</kbd> key
is <kbd>AltGr</kbd> on many layouts. On Windows with a layout like
US-International, <kbd>Ctrl</kbd> with the left <kbd>Alt</kbd> key and `[` or
`]` no longer types `«` or `»`, but the right <kbd>Alt</kbd> key still does.

On Linux, BSD and Windows the three window shortcuts cannot be used while a
layout without Latin letters is active, for example Cyrillic or Greek, the same
as <kbd>Ctrl</kbd> <kbd>Shift</kbd> <kbd>c</kbd> and <kbd>Ctrl</kbd>
<kbd>Shift</kbd> <kbd>v</kbd>.

The three levels share the same two keys on macOS:

| Switch between | Next | Previous |
|---|---|---|
| Panes | <kbd>Command</kbd> <kbd>]</kbd> | <kbd>Command</kbd> <kbd>[</kbd> |
| Tabs | <kbd>Command</kbd> <kbd>Shift</kbd> <kbd>]</kbd> | <kbd>Command</kbd> <kbd>Shift</kbd> <kbd>[</kbd> |
| Windows | <kbd>Command</kbd> <kbd>Option</kbd> <kbd>]</kbd> | <kbd>Command</kbd> <kbd>Option</kbd> <kbd>[</kbd> |

Linux, BSD and Windows have two levels, because tabs do not exist there:

| Switch between | Next | Previous |
|---|---|---|
| Panes | <kbd>Ctrl</kbd> <kbd>Shift</kbd> <kbd>}</kbd> or <kbd>Ctrl</kbd> <kbd>Tab</kbd> | <kbd>Ctrl</kbd> <kbd>Shift</kbd> <kbd>{</kbd> or <kbd>Ctrl</kbd> <kbd>Shift</kbd> <kbd>Tab</kbd> |
| Windows | <kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>]</kbd> | <kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>[</kbd> |

## Changing the shortcuts

Add bindings to `alacritty.toml`. A binding with the same key and modifiers as
a default shortcut replaces the default. This example switches windows with
other keys, for example when your keyboard layout types `[` and `]` with
<kbd>AltGr</kbd>, and binds `CreateNewPane`, which has no default:

```toml
[[keyboard.bindings]]
key = "PageDown"
mods = "Control|Shift"
action = "FocusNextWindow"

[[keyboard.bindings]]
key = "PageUp"
mods = "Control|Shift"
action = "FocusPreviousWindow"

[[keyboard.bindings]]
key = "Return"
mods = "Control|Shift"
action = "CreateNewPane"
```

The pane and window shortcuts are handled by Alacritty in every mode, so the
application in the terminal never sees them. Plain <kbd>Ctrl</kbd> <kbd>n</kbd>,
<kbd>Ctrl</kbd> <kbd>]</kbd> and <kbd>Ctrl</kbd> <kbd>[</kbd> are not window
shortcuts and still reach the application. To pass a shortcut on to the
application again, bind it to `ReceiveChar`:

```toml
[[keyboard.bindings]]
key = "Tab"
mods = "Control"
action = "ReceiveChar"
```

For the two window shortcuts on Wayland, write the same binding with
`key = "]"` and `key = "["`, both with `mods = "Control|Alt"`.
