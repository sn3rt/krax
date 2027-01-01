# krax shell integration, for zsh and bash:  eval "$(krax shell-init)"
#
# A program cannot change the folder of the shell that ran it, so after
# `krax cd` the shell goes along here. Changing another session (-t) or
# one from outside krax leaves the shell where it is.
krax() {
  if [ "${1-}" != cd ] || [ -z "${KRAX-}" ]; then
    command krax "$@"
    return
  fi
  case " $* " in
    *" -t"* | *" --target"* | *" -h"* | *" --help"*)
      command krax "$@"
      return
      ;;
  esac
  local dir
  dir="$(command krax "$@")" || return
  builtin cd -- "$dir"
}
