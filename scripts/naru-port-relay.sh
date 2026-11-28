#!/bin/sh
# Naru server writes "<key> <target>" on the first line, then the raw stream follows.
# The key is /run/naru/relay-key from naru-boot; anything else is dropped.
# The target is a port on 127.0.0.1, or host:port for the hosts naru-agent reports.
read -r key target
expected=$(cat /run/naru/relay-key 2>/dev/null) || exit 1
[ -n "$expected" ] && [ "$key" = "$expected" ] || exit 1
case "$target" in '' | *[!]0-9.:[]*) exit 1 ;; esac
case "$target" in *:*) ;; *) target="127.0.0.1:$target" ;; esac
case "${target%:*}" in 127.0.0.1 | '[::1]' | 198.19.249.2) ;; *) exit 1 ;; esac
exec /usr/local/bin/naru-netns socat - TCP:"$target"
