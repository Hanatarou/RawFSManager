# Runs independent image recipes side by side. Source it, then:
#   par cmd args...   (at most $PAR at a time; each job needs its own files)
#   par_wait          (fails if any job failed)
PAR="${PAR:-$(nproc 2>/dev/null || echo 2)}"
PAR_PIDS=()
par() {
  while (( $(jobs -rp | wc -l) >= PAR )); do sleep 0.2; done
  "$@" &
  PAR_PIDS+=($!)
}
par_wait() {
  local p rc=0
  for p in ${PAR_PIDS[@]+"${PAR_PIDS[@]}"}; do wait "$p" || rc=1; done
  PAR_PIDS=()
  return "$rc"
}
