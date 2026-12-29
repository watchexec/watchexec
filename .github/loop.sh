sw_vers
T=$(cargo test -p watchexec --test fs_worker_real --no-run --message-format=json 2>/dev/null | jq -r 'select(.executable != null and .target.name == "fs_worker_real") | .executable' | tail -1); export T
[ -x "$T" ] || { echo "no test binary: '$T'"; exit 1; }
echo "binary: $T"; cargo --version
(cd crates/lib && "$T" --list | tail -1)
mkdir -p out
end=$(( $(date +%s) + 170 )); export end
name=a_change_just_before; export name
worker(){ i=0; while [ $(date +%s) -lt $end ]; do i=$((i+1)); f=out/$1-$i.log; if $T $2 --nocapture >$f 2>&1; then r=ok; else r=FAIL; fi; grep -q SLOW $f && r=$r-slow; echo "$3 $r" >>out/results; [ $r = ok ] && rm $f; done; }
if [ "$MODE" = one ]; then for w in 1 2 3 4 5 6; do worker one$w $name one & done
else for w in 1 2; do worker full$w "" full & done; fi
wait
sort out/results | uniq -c
grep -h -E '^SLOW|panicked' out/*.log | cut -c1-200 | sed 's/([0-9]*)//' | sort | uniq -c | sort -rn | head -20
if [ "$MODE" = one ]; then for f in $(ls -t out/*.log 2>/dev/null | head -4); do echo "=== $f"; tail -60 $f | cut -c1-500; done; fi
for t in explicit-symlink burst new-directory-files; do for f in $(grep -lE "panicked" out/full*.log 2>/dev/null | xargs grep -lE "timed out.*$t|native.*weren't reported" 2>/dev/null | head -3); do echo "=== $t $f"; grep -E "$t|weren't|panicked|stopped" $f | grep -vE 'cb .*(file-[1-3]?[0-9]?[0-9]) ' | tail -45 | cut -c1-600; done; done
