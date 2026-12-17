# ctrl+shift+r: pick a seam session recorded in the current folder.
seam_cwd_picker() {
  printf '\e[=0;1u'                       # legacy keys for the picker's raw reader
  seam query --cwd "$PWD" < /dev/tty
  printf '\e[=1;1u'
}
case $TERM in (*kitty*|*ghostty*|*wezterm*)
  # In legacy encoding ctrl+shift+r and ctrl+r send the same byte. Enable the
  # kitty keyboard protocol (flag 1, "disambiguate escape codes") only while
  # readline reads a line: on when the prompt is shown, off just before the
  # command runs.
  PROMPT_COMMAND="printf '\\e[=1;1u'${PROMPT_COMMAND:+; $PROMPT_COMMAND}"
  PS0="\$(printf '\\e[=0;1u')${PS0-}"
  # Under flag 1, every modified key arrives as a CSI-u sequence; feed the
  # legacy bytes back so every existing binding still fires.
  _seam_letters=abcdefghijklmnopqrstuvwxyz
  for ((_seam_i = 0; _seam_i < 26; _seam_i++)); do
    _seam_l=${_seam_letters:_seam_i:1}
    _seam_k=$((97 + _seam_i))
    bind "\"\e[${_seam_k};5u\": \"\C-${_seam_l}\""     # ctrl+letter
    bind "\"\e[${_seam_k};7u\": \"\e\C-${_seam_l}\""   # ctrl+alt+letter
  done
  for ((_seam_k = 33; _seam_k <= 126; _seam_k++)); do
    printf -v _seam_l "\\$(printf '%03o' "$_seam_k")"
    case $_seam_l in ('"'|'\') _seam_l=\\$_seam_l ;; esac
    bind "\"\e[${_seam_k};3u\": \"\e${_seam_l}\""      # alt+printable
  done
  unset _seam_letters _seam_i _seam_l _seam_k
  bind '"\e[32;3u": "\e "'                                   # alt+space
  bind '"\e[127;3u": "\e\C-?"'                               # alt+backspace: kill word
  bind '"\e[127;5u": "\C-h"'                                 # ctrl+backspace
  bind '"\e[127;7u": "\e\C-h"'                               # ctrl+alt+backspace
  bind '"\e[13;2u": "\C-m"'                                  # shift+enter
  bind '"\e[13;3u": "\e\C-m"'                                # alt+enter
  bind '"\e[13;5u": "\C-m"'                                  # ctrl+enter
  bind '"\e[99;5u": abort'                                   # ctrl+c
  bind '"\e[27u": "\e"'                                      # bare ESC
  bind -x '"\e[114;6u": seam_cwd_picker'                  # ctrl+shift+r
esac
