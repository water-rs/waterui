[Unit]
Description={{ description }}

[Service]
ExecStart={{ exec_start }}
{%- if let Some(user) = user %}
User={{ user }}
{%- else %}
DynamicUser=yes
{%- endif %}
CapabilityBoundingSet={{ capabilities }}
AmbientCapabilities={{ capabilities }}
Restart=on-failure

[Install]
WantedBy=multi-user.target

