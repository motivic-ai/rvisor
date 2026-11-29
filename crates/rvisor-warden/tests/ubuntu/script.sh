exec 2>&1
echo "== os-release"; cat /etc/os-release
echo "== ls -la /"; ls -la / | awk 'NR > 1 { print $1, $3, $4, $NF }'
echo "== ls -l"; ls -l / | awk 'NR > 1 { print $1, $3, $4, $NF }'; ls -la /etc | awk 'NR > 1 { print $1, $3, $NF }'
echo "== id"; id
echo "== uname"; uname -s -o; uname -m | grep -qxE 'x86_64|aarch64' && echo machine-ok; uname -a | awk '{ print $1, ($3 != "") }'
echo "== pipelines"
ls /usr/bin | wc -l
grep -c '^root:' /etc/passwd
grep -E '^(root|nobody):' /etc/passwd | cut -d: -f1,3,6
sed -n 's/^NAME="\(.*\)"$/name=\1/p' /etc/os-release
awk -F: '$3 < 10 { print $1 }' /etc/passwd | sort | head -5
cut -d: -f7 /etc/passwd | sort | uniq -c | sort -rn
ls /usr/bin | head -3
ls /usr/bin | tail -3
echo "== substitution and subshells"
n=$(ls /etc | wc -l); echo "etc entries: $((n > 20))"
echo "nested: $(echo $(echo deep))"
(cd /usr && pwd); pwd
( exit 3 ); echo "subshell status $?"
x=outer; (x=inner; echo "$x"); echo "$x"
echo "== redirects"
cd /tmp
echo one > r.txt; echo two >> r.txt; cat < r.txt
ls /nonexistent 2> err.txt; echo "ls status $?"; sed 's/^ls: //' err.txt
{ echo out; echo err >&2; } > both.txt 2>&1; sort both.txt
exec 3> fd3.txt; echo via-fd3 >&3; exec 3>&-; cat fd3.txt
echo via-dev-stdout > /dev/stdout; echo via-dev-fd > /dev/fd/1
echo "== here-doc"
cat <<EOF
home=$HOME
EOF
cat <<'EOF' | tr a-z A-Z
literal $HOME
EOF
read -r a b <<< "here string"; echo "$b $a"
echo "== loops"
for i in 1 2 3; do printf '%s,' "$i"; done; echo
i=0; while [ $i -lt 5 ]; do i=$((i + 1)); done; echo "while $i"
printf 'a\nb\nc\n' | while read -r l; do echo "line $l"; done
echo "== jobs"
(sleep 0.2; echo bg-done) & pid=$!
echo "started $((pid > 0))"; wait $pid; echo "wait status $?"
(exit 7) & wait $!; echo "bg exit $?"
sleep 0.1 & sleep 0.1 & wait; echo "waited all"
echo "== exit statuses"
true; echo "true $?"; false; echo "false $?"
sh -c 'exit 42'; echo "sh $?"
/bin/nonexistent 2>/dev/null; echo "missing $?"
! false; echo "negated $?"
false || echo "or-branch"; true && echo "and-branch"
echo "== env"
export GREETING=hello; sh -c 'echo "child sees $GREETING"'
env -i FOO=bar /usr/bin/env
unset GREETING; sh -c 'echo "after unset [${GREETING:-}]"'
echo "path $PATH"
echo "== files in /tmp"
mkdir -p /tmp/a/b/c && touch /tmp/a/b/c/f && ls -R /tmp/a
echo data > /tmp/a/src; cp /tmp/a/src /tmp/a/copy; mv /tmp/a/copy /tmp/a/moved; cat /tmp/a/moved
ln -s /tmp/a/src /tmp/a/link; readlink /tmp/a/link; cat /tmp/a/link
chmod 640 /tmp/a/src; stat -c '%a %A %U %G %s %F' /tmp/a/src
stat -c '%F %N' /tmp/a/link
cp -r /tmp/a /tmp/a2; find /tmp/a2 | sort
rm -r /tmp/a /tmp/a2; ls /tmp/a 2>&1 | sed 's/^ls: //'
echo "== files in /root"
cd /root; mkdir -p work/sub; echo x > work/sub/y; mv work/sub/y work/z; ls -R work; rm -rf work; ls -A /root
echo "== ownership"
stat -c '%U:%G %a %n' /etc/shadow /usr/bin/chage /var/mail /var/local /usr/bin/passwd /tmp
echo "== find"
find / -maxdepth 2 \( -path /proc -o -path /sys -o -path /dev -o -path /run/rvisor \) -prune -o -print | sort | md5sum
find / -maxdepth 2 \( -path /proc -o -path /sys -o -path /dev -o -path /run/rvisor \) -prune -o -print | wc -l
find /etc -maxdepth 1 -name 'os-release' -type l
echo "== date and sleep"
date -u -d @0 '+%Y-%m-%d %H:%M:%S %Z'
[ "$(date +%s)" -gt 1700000000 ] && echo "date sane"
s=$(date +%s%N); sleep 0.1; e=$(date +%s%N); echo "slept $(( (e - s) >= 100000000 ))"
echo "== pid"
echo "pid $(( $$ > 0 ))"; sh -c 'echo "child pid differs $(( $$ != '$$' ))"'
echo "== proc status"
awk -v pp=$$ '/^(Name|State|Uid|Gid):/ { $1 = $1; print } /^Pid:/ { print "Pid:", ($2 != pp) } /^PPid:/ { print "PPid:", ($2 == pp) }' /proc/self/status
cat /proc/self/status | grep -c '^VmRSS:'
echo "== proc maps"
grep -q 'libc.so.6' /proc/self/maps && echo "maps libc"
grep -q '\[stack\]' /proc/self/maps && echo "maps stack"
awk '$2 ~ /^r-xp/ && $6 ~ /\/awk$|\/mawk$/ { print "maps text" }' /proc/self/maps | head -1
echo "== proc auxv"
od -An -tx8 -w16 -v /proc/1/auxv | grep -c ' 0000000000000006 0000000000001000$'
od -An -tx8 -w16 -v /proc/1/auxv | tail -1
echo "== proc self auxv"
od -An -tx8 -w16 -v /proc/self/auxv | tail -1
echo "== cpuinfo"
grep -q '^processor' /proc/cpuinfo && echo "cpuinfo processor"
grep -m1 -oE '^(flags|Features)' /proc/cpuinfo | sed 's/Features/flags/'
echo "== meminfo"
grep -E '^(MemTotal|MemFree|MemAvailable):' /proc/meminfo | awk '{ print $1, $3, ($2 > 0) }'
echo "== df"
df -P / | awk 'NR == 1 { $1 = $1; print }'
df -P / | awk 'NR == 2 { print NF, $6 }'
df -h /tmp >/dev/null; echo "df status $?"
echo "== ps"
ps -o pid=,comm= -p $$ | awk '{ print ($1 > 0), $2 }'
echo "== dpkg and apt"
dpkg -l | head -5
dpkg -l | awk '/^ii/ { n++ } END { print (n > 50) }'
apt --version | sed 's/ (.*)$//'
echo "== locks"
dpkg --audit; echo "dpkg audit $?"
apt-get check >/dev/null; echo "apt-get check $?"
flock /tmp/lock -c 'echo locked'; flock -n /tmp/lock true; echo "flock -n $?"
(flock 9; sleep 0.3) 9>/tmp/lock2 & sleep 0.1; flock -n /tmp/lock2 true; echo "contended $?"; wait
echo "== perl"
perl -e 'print "ok\n"'
perl -le 'print join ",", map { $_ * 2 } 1..3'
echo "== script by path"
printf '#!/bin/bash\necho "script args: $*"\nexit 5\n' > /tmp/s.sh; chmod +x /tmp/s.sh
/tmp/s.sh a b; echo "script exit $?"
printf '#!/bin/sh\necho "sh script $0"\n' > /tmp/t.sh; chmod 755 /tmp/t.sh; /tmp/t.sh
rm /tmp/s.sh /tmp/t.sh /tmp/r.txt /tmp/err.txt /tmp/both.txt /tmp/fd3.txt
echo "== done"
exit 9
