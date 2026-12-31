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
install-ios                 # in the dev shell, or: nix run .#install-ios
install-ios path/to.ipa     # a specific IPA
```

It downloads the newest IPA, signs it with your Apple ID and installs it. The iOS
CI job runs only on request, so if the pushed `main` has newer app code than the
newest IPA, `install-ios` offers to build it on CI first (about 15 to 30 min).
Unpushed commits are never included. It needs `gh` logged in and
`isideload-install` on the PATH.

Every run asks for the Apple ID, its password and a 2FA code. Run the same command again to renew the signature before it runs out, e.g. the day
before you need the app; settings in the app are kept. After 7 days without a
renewal iOS refuses to open the app until it is re-signed.

Tools (all free and open source):

- `isideload-install`: a small CLI around
  [isideload](https://github.com/nab138/isideload), iloader's library. Signs an IPA
  with a free Apple ID and installs it over USB.
- [iloader](https://github.com/nab138/iloader): installs
  [SideStore](https://github.com/SideStore/SideStore), optional (below).

## Optional: SideStore (renews on the phone, needs an on-device VPN app)

1. On the iPhone: install **LocalDevVPN** from the App Store (SideStore needs it on
   whenever it installs, updates or refreshes apps).
2. On Linux: run `iloader`, sign in with the Apple ID used for signing (a separate
   one is recommended), and choose "Install SideStore". iloader also places the
   pairing file SideStore needs.
3. On the iPhone: trust the developer profile (Settings → General → VPN & Device
   Management), open SideStore, sign in with the same Apple ID.
4. Add the dspctl source in SideStore (Sources → +):
   `https://github.com/dataO1/dspctl/releases/latest/download/altsource.json`
   and install dspctl from it. New releases (tags `v*`, workflow `release.yml`)
   show up there as updates.

With LocalDevVPN on, SideStore refreshes the 7-day signatures in the background;
tap the days counter in "My Apps" to refresh by hand.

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
