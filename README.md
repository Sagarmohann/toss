# Toss

Send files and folders straight from your Mac to someone else's, next to you or on the other side of the world. Drop them on a person and they go. No account, and no upload to a cloud first.

**[Download the latest release](https://github.com/sagarmohansingh02-cloud/toss/releases/latest)**

<p align="center">
  <img src="docs/images/sending.png" width="400" alt="Toss in white, sending a project to Aman, whose circle fills up as it goes.">
  <img src="docs/images/question.png" width="400" alt="Toss asking whether to accept a project from Priya.">
</p>

- **It takes the fastest way there is.** On the same Wi-Fi or cable, files stay on your network. Far apart, the two Macs talk directly over the internet.
- **It picks up where it stopped.** If the connection drops or a laptop is closed, the transfer carries on from almost the same place, even if some files in the folder changed since.
- **It waits for people.** Send to someone in your list who is away, and it goes when both of you have Toss open.
- **It's private.** Files are encrypted from one Mac to the other, and nothing arrives unless you accept it.

## Install

macOS 12 or later, on Apple silicon or Intel.

1. Download `Toss-0.1.0.dmg` from the [latest release](https://github.com/sagarmohansingh02-cloud/toss/releases/latest) and drag Toss into Applications.
2. Open Toss. It isn't notarized by Apple yet, so macOS blocks it the first time. Go to System Settings → Privacy & Security, scroll down and click **Open Anyway**.
3. Allow Toss to find devices on your local network. That is how it sees Macs near you.

The other person does the same on their Mac.

## Use it

- **Near you:** open Toss on both Macs. They show up in each other's window.
- **Far away:** press **Add**, copy your link and send it to the other person in any chat. They press **Add** and paste it, and you confirm that it was them. If you want to be sure, compare the code Toss shows you with the one in their Settings. You only do this once. A link works for one person, for 3 days, so send it privately.
- **Send:** drop files or folders on someone, or click them and choose.
- **Receive:** press **Accept**. Everything goes to your Downloads folder. Tick **Always accept** for people you trust.

Closing the window keeps Toss running, so files can still arrive. Quit it with ⌘Q.

## Good to know

- Some networks, such as offices and mobile data, block direct connections. Toss then goes through a free public relay, which is very slow for big files. Another Wi-Fi or a phone hotspot often fixes it.
- Files can be as large as your disks allow, and one transfer can hold up to 200,000 of them. For more, or for more than about 10,000 to someone who isn't in your list, zip the folder first.
- Links (symlinks) inside a folder are left out, and Toss tells you how many. Zip Mac apps before sending them, because they need theirs.
- There is no Windows, Linux or phone version yet.

## Command line

The same engine without a window:

    cargo run --release -p toss-core -- help

It keeps its own key and list, separate from the app's.

## Build it yourself

You need Xcode's command line tools, [Rust](https://rustup.rs) and [Node](https://nodejs.org).

    cargo test -p toss-core
    cd app
    npx @tauri-apps/cli@2 build --bundles app

That makes an app for the Mac you are on. `scripts/release.sh` makes the disk image for both kinds of Mac.

`core` is the engine, `app` is the Mac shell around it, and `ui` is the window. To work on the window alone, serve the `ui` folder with any local web server. It then runs with pretend people.

## How it works

Every Mac has a key, made on first launch and kept in a file only you can read. The public half is how others reach and recognize it. Connections are made with [iroh](https://github.com/n0-computer/iroh), which finds a direct way through home routers. Its public servers help the two Macs find each other. They can see that two devices connect and from which addresses, but not names, files or anything you send.

A transfer is cut into 4 MB pieces that travel side by side. They wait in a hidden folder in Downloads and get their real names once everything is there, so a half-finished transfer never looks like a finished one.

## License

[MIT](LICENSE) © Sagarmohan Singh
