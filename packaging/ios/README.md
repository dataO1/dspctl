# iOS

There is no way to build iOS apps on Linux without Apple's SDK, so CI builds
the app on a GitHub macOS runner (`.github/workflows/ci.yml`, job `ios`) and
uploads an unsigned `dspctl-unsigned.ipa`.

To install it on an iPhone without a Mac:

1. Download the `dspctl-ios-unsigned` artifact from the CI run.
2. Sign it on Linux with [`rcodesign`](https://github.com/indygreg/apple-platform-rs)
   using a certificate and provisioning profile from your Apple ID.
   A free Apple ID gives a 7-day profile; a paid developer account gives one
   year and TestFlight.
3. Install with `ideviceinstaller -i dspctl.ipa` (libimobiledevice, USB) or a
   sideloading tool.

iOS asks for local-network permission on first start; allow it, or discovery
and connections fail.
