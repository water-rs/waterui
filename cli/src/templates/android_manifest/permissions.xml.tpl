{{ begin|safe }}
{%- for permission in permissions %}
    <uses-permission android:name="{{ permission }}" />
{%- endfor %}
    {{ end|safe }}
