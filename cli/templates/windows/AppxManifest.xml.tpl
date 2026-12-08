<?xml version="1.0" encoding="utf-8"?>
<Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10"
         xmlns:uap="http://schemas.microsoft.com/appx/manifest/uap/windows10"
         xmlns:desktop6="http://schemas.microsoft.com/appx/manifest/desktop/windows10/6"
         xmlns:rescap="http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities"
         IgnorableNamespaces="uap desktop6 rescap">
  <Identity Name="{{ identity_name }}" Publisher="{{ publisher }}" Version="{{ version }}" ProcessorArchitecture="{{ architecture }}" />
  <Properties>
    <DisplayName>{{ display_name }}</DisplayName>
    <PublisherDisplayName>{{ publisher_display_name }}</PublisherDisplayName>
    <Logo>Assets\Square150x150Logo.png</Logo>
    <Description>{{ description }}</Description>
  </Properties>
  <Dependencies>
    <TargetDeviceFamily Name="Windows.Desktop" MinVersion="10.0.18362.0" MaxVersionTested="10.0.18362.0" />
  </Dependencies>
  <Resources>
    <Resource Language="en-us" />
  </Resources>
  <Applications>
    <Application Id="App" Executable="{{ executable }}" EntryPoint="Windows.FullTrustApplication">
      <uap:VisualElements DisplayName="{{ display_name }}" Description="{{ description }}" Square150x150Logo="Assets\Square150x150Logo.png" Square44x44Logo="Assets\Square44x44Logo.png" BackgroundColor="transparent" />
      {%- if has_services %}
      <Extensions>
        {%- for service in services %}
        <desktop6:Extension Category="windows.service" Executable="{{ service.executable }}" EntryPoint="Windows.FullTrustApplication">
          <desktop6:Service Name="{{ service.name }}" StartupType="{{ service.startup_type }}" StartAccount="{{ service.start_account }}"{% if let Some(arguments) = service.arguments %} Arguments="{{ arguments }}"{% endif %} />
        </desktop6:Extension>
        {%- endfor %}
      </Extensions>
      {%- endif %}
    </Application>
  </Applications>
  <Capabilities>
    <rescap:Capability Name="runFullTrust" />
    {%- if has_services %}
    <rescap:Capability Name="packagedServices" />
    {%- endif %}
    {%- if has_local_system_services %}
    <rescap:Capability Name="localSystemServices" />
    {%- endif %}
  </Capabilities>
</Package>
