sw_vers
T=$(cargo test -p watchexec --test fs_worker_real --no-run --message-format=json 2>/dev/null | jq -r 'select(.executable != null and .target.name == "fs_worker_real") | .executable' | tail -1); export T
[ -x "$T" ] || { echo "no test binary: '$T'"; exit 1; }
echo "binary: $T"; cargo --version
(cd crates/lib && "$T" --list | tail -1)
mkdir -p out
end=$(( $(date +%s) + 170 )); export end
name=a_change_just_before; export name
worker(){ i=0; while [ $(date +%s) -lt $end ]; do i=$((i+1)); f=out/$1-$i.log; if $T $2 --nocapture >$f 2>&1; then r=ok; else r=FAIL; fi; grep -q SLOW $f && r=$r-slow; echo "$3 $r" >>out/results; [ $r = ok ] && rm $f; done; }
for w in 1 2 3; do worker full$w "" full & done
for w in 1 2 3; do worker one$w $name one & done
wait
sort out/results | uniq -c
grep -h -E '^SLOW|panicked' out/*.log | cut -c1-200 | sort | uniq -c | sort -rn | head -20
for f in $(ls -t out/one*.log 2>/dev/null | head -4); do echo "=== $f"; tail -60 $f | cut -c1-500; done
for f in $(grep -lE 'SLOW|a_change_just_before.*panicked' out/full*.log 2>/dev/null | head -4); do echo "=== $f"; grep -E '^\[test\]|pathset-change|^SLOW|stopped' $f | tail -60 | cut -c1-500; done
