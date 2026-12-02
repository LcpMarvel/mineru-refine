# 共享安全 .env 加载器（供 plugin/bin/* source；不放在 bin/ 下避免污染 PATH）。
# 仅接受 KEY=VALUE 赋值行并做纯数据 $VAR / ${VAR} 展开，绝不 source/eval 执行任意 shell 命令。
# 已显式设置的进程环境变量优先于 .env（对齐 dotenvy / Bun 优先级）。

_dotenv_expand_vars() {
  local __dotenv_rest="$1" __dotenv_out="" __dotenv_ref
  while [ -n "$__dotenv_rest" ]; do
    if [[ "$__dotenv_rest" == \\\$* ]]; then
      __dotenv_out="${__dotenv_out}\$"
      __dotenv_rest="${__dotenv_rest:2}"
    elif [[ "$__dotenv_rest" =~ ^\$\{([A-Za-z_][A-Za-z0-9_]*)\}(.*)$ ]]; then
      __dotenv_ref="${BASH_REMATCH[1]}"
      __dotenv_rest="${BASH_REMATCH[2]}"
      __dotenv_out="${__dotenv_out}${!__dotenv_ref-}"
    elif [[ "$__dotenv_rest" =~ ^\$([A-Za-z_][A-Za-z0-9_]*)(.*)$ ]]; then
      __dotenv_ref="${BASH_REMATCH[1]}"
      __dotenv_rest="${BASH_REMATCH[2]}"
      __dotenv_out="${__dotenv_out}${!__dotenv_ref-}"
    else
      __dotenv_out="${__dotenv_out}${__dotenv_rest:0:1}"
      __dotenv_rest="${__dotenv_rest:1}"
    fi
  done
  printf '%s' "$__dotenv_out"
}

load_dotenv_safe() {
  local __dotenv_file="$1"
  [ -f "$__dotenv_file" ] || return 0
  local __dotenv_line __dotenv_key __dotenv_val
  while IFS= read -r __dotenv_line || [ -n "$__dotenv_line" ]; do
    __dotenv_line="${__dotenv_line%$'\r'}"
    [[ "$__dotenv_line" =~ ^[[:space:]]*($|#) ]] && continue
    if [[ "$__dotenv_line" =~ ^[[:space:]]*(export[[:space:]]+)?([A-Za-z_][A-Za-z0-9_]*)[[:space:]]*=(.*)$ ]]; then
      __dotenv_key="${BASH_REMATCH[2]}"
      __dotenv_val="${BASH_REMATCH[3]}"
    else
      continue
    fi
    # 调用方显式传入的环境变量优先于 .env
    [ -n "${!__dotenv_key+x}" ] && continue
    __dotenv_val="${__dotenv_val#"${__dotenv_val%%[![:space:]]*}"}"
    if [[ "$__dotenv_val" =~ ^\"([^\"]*)\"[[:space:]]*(#.*)?$ ]]; then
      __dotenv_val="$(_dotenv_expand_vars "${BASH_REMATCH[1]}")"
    elif [[ "$__dotenv_val" =~ ^\'([^\']*)\'[[:space:]]*(#.*)?$ ]]; then
      # 单引号按字面保留，不做变量展开
      __dotenv_val="${BASH_REMATCH[1]}"
    else
      __dotenv_val="${__dotenv_val%%[[:space:]]#*}"
      __dotenv_val="${__dotenv_val%"${__dotenv_val##*[![:space:]]}"}"
      __dotenv_val="$(_dotenv_expand_vars "$__dotenv_val")"
    fi
    export "$__dotenv_key=$__dotenv_val"
  done < "$__dotenv_file"
}
