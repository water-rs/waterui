<?xml version="1.0" encoding="utf-8"?>
<manifest xmlns:android="http://schemas.android.com/apk/res/android">
    <!-- begin waterui android manifest permissions -->
    <!-- end waterui android manifest permissions -->
    <application
        android:allowBackup="true"
        android:enableOnBackInvokedCallback="true"
        android:icon="@mipmap/ic_launcher"
        android:label="@string/app_name"
        android:resizeableActivity="true"
        android:roundIcon="@mipmap/ic_launcher_round"
        android:supportsRtl="true"
        android:theme="@style/Theme.WaterUIApp"{% if ctx.android_uses_cleartext_traffic() %}
        android:usesCleartextTraffic="true"{% endif %}{% if ctx.android_has_network_security_config() %}
        android:networkSecurityConfig="@xml/waterui_network_security_config"{% endif %}>
        <activity
            android:name=".MainActivity"
            android:configChanges="screenSize|smallestScreenSize|screenLayout|orientation|keyboardHidden|uiMode|locale|layoutDirection"
            android:exported="true"
            android:windowSoftInputMode="adjustNothing"
            android:launchMode="singleTask"
            android:theme="@style/Theme.WaterUIApp.Launch">
            <intent-filter>
                <action android:name="android.intent.action.MAIN" />
                <category android:name="android.intent.category.LAUNCHER" />
            </intent-filter>
{%- for link in ctx.links.universal_links() %}
            <intent-filter android:autoVerify="true">
                <action android:name="android.intent.action.VIEW" />
                <category android:name="android.intent.category.DEFAULT" />
                <category android:name="android.intent.category.BROWSABLE" />
{%- if link.path_prefixes().is_empty() %}
                <data android:scheme="https" android:host="{{ link.host() }}" />
{%- else %}
{%- for prefix in link.path_prefixes() %}
                <data android:scheme="https" android:host="{{ link.host() }}" android:pathPrefix="{{ prefix|escape("xml") }}" />
{%- endfor %}
{%- endif %}
            </intent-filter>
{%- endfor %}
{%- if !ctx.links.schemes().is_empty() %}
            <intent-filter>
                <action android:name="android.intent.action.VIEW" />
                <category android:name="android.intent.category.DEFAULT" />
                <category android:name="android.intent.category.BROWSABLE" />
{%- for scheme in ctx.links.schemes() %}
                <data android:scheme="{{ scheme }}" />
{%- endfor %}
            </intent-filter>
{%- endif %}
        </activity>
{%- if ctx.android_has_asset_statements() %}
        <meta-data
            android:name="asset_statements"
            android:resource="@string/asset_statements" />
{%- endif %}
        <provider
            android:name="dev.waterui.hydrolysis.LaunchEnvironmentProvider"
            android:authorities="${applicationId}.waterui.launch-environment"
            android:exported="true"
            android:permission="android.permission.DUMP"
            android:grantUriPermissions="false" />
        <!-- begin waterui android manifest components -->
        <!-- end waterui android manifest components -->
    </application>

</manifest>
