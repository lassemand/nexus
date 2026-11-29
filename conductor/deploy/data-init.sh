#!/bin/sh
#
# What the chart's `data-sticky-bit` init container runs, as root with only the
# CHOWN and FOWNER capabilities (no DAC_OVERRIDE), so every step must be one
# those allow: root writes only into directories root owns at that moment.
#
#   /data                   sticky, so the reviewer cannot rename the agents' directories
#   /data/review            the agent's (uid 1000), 0755
#   /data/review/checkouts  the reviewer's (uid 1001), 0755; the agent cannot
#                           make a directory the reviewer owns
#
# /data/review is handed to root while checkouts is made (it may exist, owned
# by the agent, from an earlier rollout) and back to the agent last.
set -eu
chmod 1777 /data
mkdir -p /data/review
chown 0:0 /data/review
chmod 0755 /data/review
install -d -o 1001 -g 1001 -m 0755 /data/review/checkouts
chown 1000:1000 /data/review
