#!/usr/bin/env bash
# On a Mac with the Linux VM: writes down what could hold up a person's keys. Each line is a time, how long it took and
# where: keys (to the VM and back), vm (its own clock ticks late), disk (a small write to the shared folder), mac.
out=/tmp/lima/work/stalls
mkdir -p "$out"
perl -MIPC::Open2 -MTime::HiRes=time,sleep -e '
  $| = 1; open2($o, $i, qw(limactl shell --workdir / box cat)); select((select($i), $| = 1)[0]);
  while (1) { $t = time; print $i "x\n"; defined <$o> or last; $d = time - $t; printf "%.1f %.2f keys\n", $t, $d if $d > 0.2; sleep 0.05 }' > "$out/keys.txt" 2>&1 &
perl -MTime::HiRes=time,sleep -e '
  $| = 1; $l = time; while (1) { sleep 0.05; $n = time; printf "%.1f %.2f mac\n", $l, $n - $l if $n - $l > 0.25; $l = $n }' > "$out/mac.txt" 2>&1 &
limactl shell --workdir / box perl -MTime::HiRes=time,sleep -e '
  $| = 1; $l = time; while (1) { sleep 0.05; $n = time; printf "%.1f %.2f vm\n", $l, $n - $l if $n - $l > 0.25; $l = $n }' < /dev/null > "$out/vm.txt" 2>&1 &
limactl shell --workdir / box perl -MTime::HiRes=time,sleep -e '
  $| = 1; while (1) { $t = time; open F, ">", "/tmp/lima/work/stalls/probe"; print F "x"; close F; unlink "/tmp/lima/work/stalls/probe"; $d = time - $t; printf "%.1f %.2f disk\n", $t, $d if $d > 0.2; sleep 0.1 }' < /dev/null > "$out/disk.txt" 2>&1 &
while sleep 5; do ps -axo time=,command= | grep '[k]airosd' | sed "s/^/$(date +%s) /"; done > "$out/kairosd.txt" 2>&1 &
