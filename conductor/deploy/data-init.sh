#!/bin/sh
#
# What the chart's `data-sticky-bit` init container runs, as root with only the
# CHOWN and FOWNER capabilities (no DAC_OVERRIDE), so every step must be one
# those allow: root writes only into directories root owns at that moment.
#
#   /data                   sticky, so the reviewer cannot rename the agents' directories
#   /data/review            the agent's (uid 1000), group reviewer (1001), 0750:
#                           the architect uid (1002) cannot enter it, so it
#                           cannot read the reviewer's token
#   /data/review/checkouts  the reviewer's (uid 1001), 0755; the agent cannot
#                           make a directory the reviewer owns
#   /data/architect         the agent's, 0755; jobs/ in it too: conductor writes
#                           the job folders there and the architect reads them
#   /data/architect/home    the architect's (uid 1002), 0700
#
# /data/review is handed to root while checkouts is made (it may exist, owned
# by the agent, from an earlier rollout) and back to the agent last; the same
# for /data/architect. The pod's fsGroup rewrites groups at every mount, which
# is before this runs.
set -eu
chmod 1777 /data
mkdir -p /data/review
chown 0:0 /data/review
chmod 0755 /data/review
install -d -o 1001 -g 1001 -m 0755 /data/review/checkouts
chown 1000:1001 /data/review
chmod g-s /data/review
chmod 0750 /data/review
mkdir -p /data/architect
chown 0:0 /data/architect
chmod 0755 /data/architect
install -d -o 1002 -g 1002 -m 0700 /data/architect/home
install -d -o 1000 -g 1000 -m 0755 /data/architect/jobs
chmod g-s /data/architect /data/architect/home /data/architect/jobs
chown 1000:1000 /data/architect
