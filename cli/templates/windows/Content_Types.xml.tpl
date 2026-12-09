<?xml version="1.0" encoding="utf-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  {%- for content_type in content_types %}
  <Default Extension="{{ content_type.extension }}" ContentType="{{ content_type.content_type }}" />
  {%- endfor %}
  {%- for part in overrides %}
  <Override PartName="{{ part.part_name }}" ContentType="{{ part.content_type }}" />
  {%- endfor %}
  <Override PartName="/AppxBlockMap.xml" ContentType="application/vnd.ms-appx.blockmap+xml" />
</Types>
