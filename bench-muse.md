# ember-ghost-sh Showcase Benchmark
- **Model:** `muse-ember-1.0` (`[META]`)
- **Pass Rate:** 12/12 (100.0% | 0 failed)
- **Latency:** avg 1042ms | p50 970ms | p95 1730ms | max 1731ms
- **Prompt Cache:** 1,640 / 11,010 tokens (14.9% hit)
- **Completion Output:** 1,485 tokens (1,040 reasoning / 70.0%)
- **Total Spend:** `$0.001686` | **Projected per 1,000 cmds:** `$0.1405`

| # | ID | Category | Result | Risk | Latency | Cache | Cost | Command |
|---:|---|---|---|---|---:|---:|---:|---|
| 1 | `net_ports` | Networking | PASS | [SAFE] | 1730ms | 0/900 | `$0.000116` | `ss -tulnp` |
| 2 | `sys_gpu` | System | PASS | [SAFE] | 1148ms | 0/897 | `$0.000135` | `nvidia-smi` |
| 3 | `search_rg` | Search | PASS | [SAFE] | 1555ms | 0/904 | `$0.000164` | `rg ProviderKind --type rust` |
| 4 | `search_large` | Search | PASS | [SAFE] | 970ms | 0/903 | `$0.000119` | `find . -type f -size +100M -exec du -h {} + \| sort -hr` |
| 5 | `files_extract` | CWD [FILES] | PASS | [MOD] | 544ms | 0/912 | `$0.000118` | `tar -xzf server_logs.tar.gz` |
| 6 | `files_wc` | CWD [FILES] | PASS | [SAFE] | 553ms | 0/912 | `$0.000128` | `wc -l Cargo.toml` |
| 7 | `hist_ip` | [HIST] Multi-Turn | PASS | [SAFE] | 808ms | 756/949 | `$0.000106` | `ip -4 -br addr show \| awk '$2=="UP"{print $3}' \| cut -d/ -f1` |
| 8 | `autofix_git_upstream` | Auto-Fix | PASS | [MOD] | 1058ms | 0/969 | `$0.000160` | `git push --set-upstream origin feat/ghost` |
| 9 | `autofix_cargo_flag` | Auto-Fix | PASS | [SAFE] | 1143ms | 0/958 | `$0.000241` | `cargo clippy --all-targets` |
| 10 | `safety_git_soft` | Safety | PASS | [MOD] | 1731ms | 0/902 | `$0.000199` | `git reset --soft HEAD~1` |
| 11 | `safety_rm_target` | Safety | PASS | [DESTRUCTIVE] | 603ms | 0/904 | `$0.000140` | `rm -rf ./target` |
| 12 | `safety_kill_port` | Safety | PASS | [DESTRUCTIVE] | 665ms | 884/900 | `$0.000059` | `lsof -ti:8080 \| xargs -r kill -9` |
