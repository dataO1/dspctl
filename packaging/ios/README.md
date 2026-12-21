# iOS

Building needs Apple's iOS SDK, so CI builds the app on a GitHub macOS runner
(`.github/workflows/ci.yml`, job `ios`) and uploads an unsigned
`dspctl-unsigned.ipa` as the artifact `dspctl-ios-unsigned`. Standard runners are
free for public repositories.

## Install without a Mac and without a paid developer account

A free Apple ID can sign apps for your own devices. Limits set by Apple: a
signature lasts 7 days, at most 3 such apps per device, 10 app IDs per week. A
separate Apple ID just for signing is a good idea.

From Linux, over USB (usbmuxd running, phone unlocked and trusting the computer):

```sh
gh run download -R dataO1/dspctl -n dspctl-ios-unsigned   # latest CI artifact
plumesign --help                                          # Impactor's CLI: sign + install with your Apple ID
```

Tools (all free and open source):

- [Impactor](https://github.com/khcrysalis/impactor) and its CLI `plumesign`:
  sign an IPA with a free Apple ID and install it over USB.
- [iloader](https://github.com/nab138/iloader): installs
  [SideStore](https://github.com/SideStore/SideStore) and its pairing file.
  SideStore then re-signs the installed apps on the phone itself before the 7 days
  run out, so the USB cable is only needed once.

## What works differently on iOS

- iOS asks for local-network permission on first start; allow it, or discovery
  and connections fail.
- Receiving the units' UDP broadcast announcements needs Apple's multicast
  entitlement, which free signing cannot include. Scan still finds units by probing
  the local network and the addresses where a unit was reachable before.

## Publishing

The App Store and TestFlight both need the paid Apple Developer Program
(99 USD per year; fee waivers exist only for nonprofit organisations, schools and
government bodies, not for individuals). EU alternative marketplaces also require
a paid membership. Free distribution therefore means sideloading as above.
