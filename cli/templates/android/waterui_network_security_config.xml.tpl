<?xml version="1.0" encoding="utf-8"?>
<network-security-config>
{% if allow_arbitrary_loads %}
    <base-config cleartextTrafficPermitted="true" />
{% else %}
    <base-config cleartextTrafficPermitted="false" />
{% if allow_local_networking %}
    <domain-config cleartextTrafficPermitted="true">
        <domain includeSubdomains="false">localhost</domain>
        <domain includeSubdomains="false">127.0.0.1</domain>
        <domain includeSubdomains="false">10.0.2.2</domain>
    </domain-config>
{% endif %}
{% if !cleartext_domains.is_empty() %}
    <domain-config cleartextTrafficPermitted="true">
{% for domain in cleartext_domains %}
        <domain includeSubdomains="true">{{ domain }}</domain>
{% endfor %}
    </domain-config>
{% endif %}
{% endif %}
</network-security-config>
