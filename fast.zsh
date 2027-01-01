# This function runs in the command shell. Never evaluate the command here.
() {
  # Codex restores its snapshot, then execs zsh again with the real command.
  if [[ -n ${CODEX_TOOL_CALL_ID:-} && ${ZSH_EXECUTION_STRING:-} == __CODEX_SNAPSHOT_OVERRIDE_SET_0=*$'\n'"exec '/usr/bin/zsh' -c '"*"'" ]]; then
    return 0
  fi
  [[ -r /proc/self/cgroup && $(</proc/self/cgroup) == */app-t3code-agents.slice/*t3code-@PROVIDER@-*.scope ]] || return 0
  local line=${ZSH_EXECUTION_STRING:-} list=$HOME/.config/t3-memory-guard/fast-commands
  local -a words
  local program allowed
  if [[ -n $line && -r $list && $line != *[^a-zA-Z0-9_./,:@%+=\ \'\"\-]* ]]; then
    words=( "${(@Q)${(z)line}}" )
    program=${words[1]:-}
    allowed=$'\n'"$(<"$list")"$'\n'
    if [[ -n $program && $allowed == *$'\n'"${program}"$'\n'* ]]; then
      case $program in
        find) [[ "${(j: :)words}" != *-exec* && "${(j: :)words}" != *-ok* ]] && return 0 ;;
        rg) [[ -z ${RIPGREP_CONFIG_PATH:-} && "${(j: :)words}" != *--pre* &&
               "${(j: :)words}" != *--hostname-bin* && "${(j: :)words}" != *--search-zip* &&
               -z "${(M)words[@]:#-*z*}" ]] && return 0 ;;
        *) return 0 ;;
      esac
    fi
  fi
  local REPLY answer socket=$HOME/.config/t3-memory-guard/dispatch.sock
  if [[ -S $socket ]] && zmodload zsh/net/socket 2>/dev/null && zsocket "$socket" 2>/dev/null; then
    local fd=$REPLY tool=${CODEX_TOOL_CALL_ID:--}
    local first=${line%%[[:space:]]*}
    [[ $first == *[^a-zA-Z0-9_./+-]* ]] && first=shell
    print -ru "$fd" -- "@PROVIDER@ $T3CODE_THREAD_ID $tool ${first[1,48]}" &&
      IFS= read -r -t 0.25 -u "$fd" answer
    exec {fd}>&-
    [[ $answer == ok ]] && return 0
  fi
  @ENTER@ || print -u2 'Warning: T3 command running without per-command memory protection'
}
