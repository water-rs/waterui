#!/bin/sh
set -e
if [ -d /run/systemd/system ] && {{ removing }}; then
    systemctl disable --now{% for unit in units %} {{ unit }}{% endfor %}
fi

