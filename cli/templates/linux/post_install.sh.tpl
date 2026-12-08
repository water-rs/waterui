#!/bin/sh
set -e
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload
    systemctl enable --now{% for unit in units %} {{ unit }}{% endfor %}
fi

