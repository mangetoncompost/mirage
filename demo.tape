# Records assets/demo.gif:
#
#   cargo build --release && vhs demo.tape
#
# Mirage runs in a throwaway home (/tmp/mirage-demo) against a stand-in
# tracker on 127.0.0.1 (scripts/demo), so no real tracker is contacted.

Output assets/demo.gif

Set Shell "bash"
Set FontSize 16
Set Width 1180
Set Height 660
Set Padding 18
Set Theme "Dracula"
Set TypingSpeed 75ms
# Headless Chrome cannot capture 50 frames a second here, and a GIF built
# from fewer frames than announced plays fast.
Set Framerate 12

Hide
Type "rm -rf /tmp/mirage-demo && python3 scripts/demo/setup.py /tmp/mirage-demo 18081"
Enter
Type "python3 scripts/demo/tracker.py 18081 & TRACKER=$!"
Enter
Type "export PATH=$PWD/target/release:$PATH HOME=/tmp/mirage-demo/home"
Enter
Type "export XDG_CONFIG_HOME=$HOME/.config XDG_STATE_HOME=$HOME/.local/state"
Enter
Type "export COLORTERM=truecolor LANG=en_US.UTF-8 PS1='$ ' && cd && clear"
Enter
Sleep 1s
Show

# Start with one more torrent, copied into the folder first.
Type "mirage ~/drop/Sintel.2010.4K.mkv.torrent"
Sleep 600ms
Enter
Sleep 6s

# Its detail card, then the last announce as sent.
Down
Sleep 400ms
Down
Sleep 700ms
Enter
Sleep 2.5s
Type "w"
Sleep 3s
Escape
Sleep 1s

# Speeds, the ratio graph, settings.
Type "2"
Sleep 2.5s
Type "3"
Sleep 3s
Type "4"
Sleep 3s
Type "1"
Sleep 3s

Hide
Type "q"
Sleep 2s
Type "kill $TRACKER"
Enter
Show
