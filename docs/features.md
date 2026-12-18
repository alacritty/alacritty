# Features

This document gives an overview over Alacritty's features beyond its terminal
emulation capabilities. To get a list with supported control sequences take a
look at the [alacritty-escapes(7) manpage].

[alacritty-escapes(7) manpage]: ../extra/man/alacritty-escapes.7.scd

## Vi Mode

The vi mode allows moving around Alacritty's viewport and scrollback using the
keyboard. It also serves as a jump-off point for other features like search and
opening URLs with the keyboard. By default you can launch it using
<kbd>Ctrl</kbd> <kbd>Shift</kbd> <kbd>Space</kbd>.

### Motion

The cursor motions are setup by default to mimic vi, however they are fully
configurable. If you don't like vi's bindings, take a look at the configuration
file to change the various movements.

### Selection

One useful feature of vi mode is the ability to make selections and copy text to
the clipboard. By default you can start a selection using <kbd>v</kbd> and copy
it using <kbd>y</kbd>. All selection modes that are available with the mouse can
be accessed from vi mode, including the semantic (<kbd>Alt</kbd> <kbd>v</kbd>),
line (<kbd>Shift</kbd> <kbd>v</kbd>) and block selection (<kbd>Ctrl</kbd>
<kbd>v</kbd>). You can also toggle between them while the selection is still
active.

## Search

Search allows you to find anything in Alacritty's scrollback buffer. You can
search forward using <kbd>Ctrl</kbd> <kbd>Shift</kbd> <kbd>f</kbd> (<kbd>Command</kbd> <kbd>f</kbd> on macOS) and
backward using <kbd>Ctrl</kbd> <kbd>Shift</kbd> <kbd>b</kbd> (<kbd>Command</kbd> <kbd>b</kbd> on macOS).

### Vi Search

In vi mode the search is bound to <kbd>/</kbd> for forward and <kbd>?</kbd> for
backward search. This allows you to move around quickly and help with selecting
content. The `SearchStart` and `SearchEnd` keybinding actions can be bound if
you're looking for a way to jump to the start or the end of a match.

### Normal Search

During normal search you don't have the opportunity to move around freely, but
you can still jump between matches using <kbd>Enter</kbd> and <kbd>Shift</kbd>
<kbd>Enter</kbd>. After leaving search with <kbd>Escape</kbd> your active match
stays selected, allowing you to easily copy it.

## Hints

Terminal hints allow easily interacting with visible text without having to
start vi mode. They consist of a regex that detects these text elements and then
either feeds them to an external application or triggers one of Alacritty's
built-in actions.

Hints can also be triggered using the mouse or vi mode cursor. If a hint is
enabled for mouse interaction and recognized as such, it will be underlined when
the mouse or vi mode cursor is on top of it. Using the left mouse button or
<kbd>Enter</kbd> key in vi mode will then trigger the hint.

Hints can be configured in the `hints` and `colors.hints` sections in the
Alacritty configuration file.

## Selection expansion

After making a selection, you can use the right mouse button to expand it.
Double-clicking will expand the selection semantically, while triple-clicking
will perform line selection. If you hold <kbd>Ctrl</kbd> while expanding the
selection, it will switch to the block selection mode.

## Opening URLs with the mouse

You can open URLs with your mouse by clicking on them. The modifiers required to
be held and program which should open the URL can be setup in the configuration
file. If an application captures your mouse clicks, which is indicated by a
change in mouse cursor shape, you're required to hold <kbd>Shift</kbd> to bypass
that.

## Multi-Window

Alacritty supports running multiple terminal emulators from the same Alacritty
instance. New windows can be created either by using the `CreateNewWindow`
keybinding action, or by executing the `alacritty msg create-window` subcommand.
The `CreateNewWindow` action is bound to <kbd>Ctrl</kbd> <kbd>Shift</kbd>
<kbd>n</kbd> (<kbd>Command</kbd> <kbd>n</kbd> on macOS).

The `FocusNextWindow` and `FocusPreviousWindow` keybinding actions switch
between the windows of an instance, in the order the windows were created in
and wrapping around at both ends. They are bound to <kbd>Ctrl</kbd>
<kbd>Alt</kbd> <kbd>]</kbd> and <kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>[</kbd>
(<kbd>Command</kbd> <kbd>Option</kbd> <kbd>]</kbd> and <kbd>Command</kbd>
<kbd>Option</kbd> <kbd>[</kbd> on macOS). A minimized window is restored when
it is switched to. Switching windows is not supported on Wayland, where these
bindings have no visible effect.

The default window bindings are active in every mode and aren't sent to the
application running in the terminal. On Linux, BSD and Windows, the bindings
for switching windows require a keyboard layout which types <kbd>]</kbd> and
<kbd>[</kbd> without <kbd>AltGr</kbd>. With other layouts, like the German
one, they can't be used on Windows and require <kbd>AltGr</kbd> as a fourth
key on Linux and BSD, so the actions should be bound to different keys.

## Panes

Every window can be split into multiple panes, which are shown side by side.
Each pane is an independent terminal running its own shell, with its own size
in columns and lines. All panes keep updating on screen, while only the focused
pane receives the input of the keyboard.

### Splitting

<kbd>Ctrl</kbd> <kbd>Shift</kbd> <kbd>d</kbd> (<kbd>Command</kbd> <kbd>d</kbd>
on macOS) splits the focused pane and places a new pane on its right, while
<kbd>Ctrl</kbd> <kbd>Shift</kbd> <kbd>e</kbd> (<kbd>Command</kbd>
<kbd>Shift</kbd> <kbd>d</kbd> on macOS) places the new pane below it.

A split divides the focused pane in half. The new pane receives the focus and
runs the shell from the `terminal.shell` configuration option, even if the
window was started with a different command using `-e`. On Linux, BSD and macOS
it starts in the working directory of the foreground process of the pane it was
split from.

A split is refused, so nothing happens, when either half would be smaller than
10 columns by 3 lines.

The content of a pane which becomes narrower is rewrapped, like it is when the
window is resized. The font size is shared by all panes of a window.

### Focus

You can focus the next pane using <kbd>Ctrl</kbd> <kbd>Shift</kbd> <kbd>}</kbd>
or <kbd>Ctrl</kbd> <kbd>Tab</kbd> (<kbd>Command</kbd> <kbd>]</kbd> on macOS)
and the previous pane using <kbd>Ctrl</kbd> <kbd>Shift</kbd> <kbd>{</kbd> or
<kbd>Ctrl</kbd> <kbd>Shift</kbd> <kbd>Tab</kbd> (<kbd>Command</kbd>
<kbd>[</kbd> on macOS). Panes are ordered the way they appear in the window,
with the panes on the left or at the top of a split coming before the ones on
its right or at its bottom. Focusing wraps around at both ends.

A pane is also focused by clicking it with the left mouse button, which is
described in the Mouse section below.

Keyboard input, IME, the blinking cursor, hints, the search bar and the message
bar belong to the focused pane, and the window title follows it. All other
panes show the cursor of an unfocused window, which is hollow unless
`cursor.unfocused_hollow` is disabled. Leaving a pane or splitting it cancels
its active search.

The visual bell only flashes the pane which rang it. Only the focused pane of a
focused window is able to access the clipboard through the `OSC 52` escape
sequence.

### Pane indicator

While a window has more than one pane, every pane is surrounded by a thin frame.
The frame of the focused pane uses the `colors.normal.blue` color from the
configuration, while the frames of all other panes use the background color
mixed with 25% of the foreground color. The frame is 2 pixels thick, scaled by
the scale factor of the display, and can't be configured yet.

A window with a single pane has no frame and looks exactly like it does without
panes.

### Closing

The focused pane is closed using <kbd>Ctrl</kbd> <kbd>Shift</kbd> <kbd>w</kbd>
(<kbd>Command</kbd> <kbd>Shift</kbd> <kbd>w</kbd> on macOS), which terminates
its shell. A pane also closes once its shell exits. The area of a closed pane
is given back to the neighboring pane it shared its split with, or to the panes
this neighbor has been split into since. If the closed pane was focused, the
focus moves to a pane in that area.

The window closes together with its last pane, while the `Quit` keybinding
action and closing the window always close all of its panes. With the `--hold`
flag, a pane stays open after its shell has exited until it is closed using the
`ClosePane` keybinding action.

### Mouse

While a window has more than one pane, pressing the left mouse button on a pane
which is not focused focuses it. The same click also acts in that pane like any
other click. It starts a selection, so dragging selects text and a double click
selects a word. If the application in that pane has enabled mouse reporting,
the click is reported to it with a position relative to that pane.

A press on the frame of another pane only focuses that pane, so nothing is
selected or reported to its application. Every pane has its own frame, which
means that the line between two panes is split in half, with each half
belonging to the pane next to it. A press on the frame of the focused pane does
nothing, and the frames can't be dragged to resize the panes.

Only the left mouse button changes the focus. The middle and right mouse
buttons and the mouse wheel do nothing above another pane or a frame, and touch
input never changes the focus. Moving the pointer doesn't change the focus
either, so a selection which was started in the focused pane continues while
the pointer is dragged above another pane or a frame. As long as the pointer
hasn't been moved above the window, the mouse wheel scrolls the focused pane.

The click which focuses a pane never triggers a hint, so it doesn't open a URL
or hyperlink, no matter how long the button is held. Hints aren't highlighted
in a pane which is not focused, so there is no way to see what the click would
open. For 400 milliseconds after a click has changed the focus, other clicks
don't trigger hints either. A click which was held back this way isn't
repeated, so click again after a short pause.

A mouse button which is held while the focus changes, or while the focused pane
is split, closed or resized by another pane closing, is released at that
moment. A selection which was being dragged is finished and copied as if the
button had been let go, and the actual release of the button is ignored. The
selection is not copied when the shell of a pane exiting has caused the change.

After a pane has closed because its shell has exited, clicks don't trigger
hints until the pointer has moved and 400 milliseconds have passed. The
remaining panes are resized at that moment, which can put different text below
a pointer which is resting.

Hints which are triggered using the keyboard are never held back. Switching,
splitting and closing panes using key bindings doesn't hold back the hints of
the next click either.

### Limitations

Panes are part of the Alacritty process, so they can't be detached and
reattached like the sessions of tmux. They also aren't available while
recording a ref test using `--ref-test`.

### Key bindings

The corresponding keybinding actions are `SplitRight`, `SplitDown`,
`FocusNextPane`, `FocusPreviousPane` and `ClosePane`. The `CreateNewPane`
action splits the focused pane along its longer side and has no default binding.

The default bindings are active in every mode, including vi mode and search.
Since these key combinations are handled by Alacritty, they aren't sent to the
application running in the terminal. They can be changed or disabled like any
other binding. To pass one of them on to the application again, bind it to the
`ReceiveChar` action:

```toml
[[keyboard.bindings]]
key = "Tab"
mods = "Control"
action = "ReceiveChar"
```
