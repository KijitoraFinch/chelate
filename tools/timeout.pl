#!/usr/bin/perl
# timeout.pl <seconds> <command...>: runs the command, killing it and
# everything it started if it is still going after that long, in which case
# this exits with 124. (QEMU survives a plain alarm signal, and outlives a
# script that started it.)
my $seconds = shift;
my $pid = fork;
if (!$pid) {
    # A process group of its own, so that the whole of it can be killed.
    setpgrp(0, 0);
    exec @ARGV or die "cannot run $ARGV[0]: $!";
}
$SIG{ALRM} = sub { kill "KILL", -$pid };
alarm $seconds;
waitpid $pid, 0;
exit(124) if $? & 127;
exit($? >> 8);
