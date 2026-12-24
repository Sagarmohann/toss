# Toss

Send files and folders of any size straight to someone else's Mac, Windows PC or Android phone, next to you or on the other side of the world. Drop them on a person and they go. No account, and no upload to a cloud first.

| | Download | Needs |
|---|---|---|
| **Mac** | [Toss.dmg](https://github.com/sagarmohansingh02-cloud/toss/releases/latest/download/Toss.dmg) | macOS 12 or later, Apple silicon or Intel |
| **Windows** (beta) | [Toss-Setup.exe](https://github.com/sagarmohansingh02-cloud/toss/releases/latest/download/Toss-Setup.exe) | Windows 10 or 11, 64-bit |
| **Android** (beta) | [Toss.apk](https://github.com/sagarmohansingh02-cloud/toss/releases/latest/download/Toss.apk) | Android 11 or later, 64-bit |

<p align="center">
  <img src="docs/images/sending.png" width="400" alt="Toss in white, sending a project to Aman, whose circle fills up as it goes.">
  <img src="docs/images/question.png" width="400" alt="Toss asking whether to accept a project from Priya.">
</p>

- **It takes the fastest way there is.** On the same Wi-Fi or cable, files stay on your network. Far apart, the two devices talk directly over the internet whenever their networks allow it.
- **It picks up where it stopped.** If the connection drops or a laptop is closed, the transfer carries on from almost the same place, even if some files in the folder changed since.
- **It waits for people.** Send to someone in your list who is away, and it goes when both of you have Toss open.
- **It's private.** Files are encrypted from one device to the other, and nothing arrives unless you accept it.

## Install

Toss is free and not registered with Apple, Microsoft or Google, so each system asks once whether you trust it.

**Mac**

1. Open `Toss.dmg` and drag Toss into Applications.
2. Open Toss. macOS blocks it the first time. Go to System Settings → Privacy & Security, scroll down and click **Open Anyway**.
3. Allow Toss to find devices on your local network. That is how it sees others near you.

**Windows**

1. Open `Toss-Setup.exe`. If Windows says it protected your PC, click **More info**, then **Run anyway**.
2. Say **Yes** when Windows asks for permission. It lets devices on your network find Toss, and nothing else. With No, people you added by link still work, but nearby devices may not show up.

**Android**

1. Open `Toss.apk` on the phone and allow your browser to install apps when it asks.
2. Open Toss. If you switch to another app, it finishes what is moving and then closes by itself.

## Use it

- **Near you:** open Toss on both devices. They show up in each other's window.
- **Far away:** press **Add**, and send your link to the other person in any chat. They press **Add** and paste it, and you confirm that it was them. If you want to be sure, compare the code Toss shows you with the one in their Settings. You only do this once. A link works for one person, for 3 days, so send it privately.
- **Send:** drop files or folders on someone, or click them and choose. On Windows and Android, folders have their own button. On a phone you can also share to Toss from any app, then tap who gets it.
- **Receive:** press **Accept**. Everything goes to your Downloads folder. Tick **Always accept** for people you trust.

Toss only runs while it is open, and never stays in the background. Close it in the middle of a transfer and it finishes that first, then ends by itself; close it once more to stop right away. To send or receive, both of you have Toss open.

## For AI agents

Agents on your Mac or PC can send files to people in your list, and wait for files from them. In Toss, open Settings and press **Connect an AI agent**, then paste the text to your agent. It works with any that speaks MCP.

You stay in charge. Toss asks you in its window before an agent may use it at all, and again for everything it wants to send, unless you allowed one folder for one person. Agents can't add people, accept files, or pick system folders, your whole home folder, or anything whose name starts with a dot. Hidden files inside a folder they send go along, and Toss warns you about names that look like passwords or keys.

This protects you from an agent that was talked into something. It can't stop a program that already does as it likes under your account.

## Good to know

- Some networks, such as offices and mobile data, block direct connections. Toss then goes through a free public relay, which is very slow for big files. Another Wi-Fi or a phone hotspot often fixes it.
- Files can be as large as the free space on the other device, and one transfer can hold up to 200,000 of them. For more, or for more than about 10,000 to someone who isn't in your list, zip the folder first.
- Links (symlinks) inside a folder are left out, and Toss tells you how many. Zip Mac apps before sending them, because they need theirs.
- Names that Windows or Android don't allow, such as `what?.txt`, get an underscore there.
- To keep a nearby device away, press **Block** next to it in Settings.
- There is no Linux or iPhone app yet. The command line below runs on Linux.

## Command line

`toss` does the same without a window, for servers and scripts:

    cargo run --release -p toss-core -- help

With the app installed, it uses the app's key and list. It is part of the app: `/Applications/Toss.app/Contents/MacOS/toss-app` on a Mac, `toss.exe` in the program's folder on Windows. Add `--json` for answers a program can read.

## Build it yourself

You need [Rust](https://rustup.rs) 1.100 or later, [Node](https://nodejs.org), and Xcode's command line tools on a Mac or Visual Studio's C++ tools on Windows.

    cargo test -p toss-core
    cd app
    npx @tauri-apps/cli@2 build --bundles app

That makes an app for the Mac you are on. `scripts/release.sh` makes the disk image for both kinds of Mac, `scripts/release-android.sh` the Android app, and the [workflow](.github/workflows/windows.yml) shows each step for Windows.

`core` is the engine, `app` is what goes around it on each system, and `ui` is the window. To work on the window alone, serve the `ui` folder with any local web server. It then runs with pretend people.

## How it works

Every device has a key, made on first launch and kept in a file only you can read. The public half is how others reach and recognize it. Connections are made with [iroh](https://github.com/n0-computer/iroh), which finds a direct way through home routers. Its public servers help two devices find each other. They can see that they connect and from which addresses, but not names, files or anything you send.

A transfer is cut into 4 MB pieces that travel side by side. They wait in a hidden folder in Downloads and get their real names once everything is there, so a half-finished transfer never looks like a finished one.

## License

[MIT](LICENSE) © Sagarmohan Singh
