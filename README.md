<div align="center">

<img src="resources/hydrant-icon.png" width="112" alt="Hydrant's logo, a small fire hydrant"/>

# Hydrant

**[Hydra](https://github.com/hydralauncher/hydra), with a bit added on the end.**

[Download](https://github.com/nodebil/hydrant/releases) · [Ideas and bugs](https://github.com/nodebil/hydrant/issues)

<img src="docs/hydrant.png" alt="A game page in Hydrant"/>

</div>

<br>

Hydrant is an unofficial fork of the Hydra game launcher. You get all of Hydra 5, more ways to find a game, and a say in how the launcher looks and behaves. When Hydra gets a new version, Hydrant merges it, and new things of its own keep coming in between.

## What it adds

- **Live sources** ([how it looks](docs/hydrant-sources.png)). Open Hydrant sources on a game and each one searches its own site right then. No lists to find, add or keep up to date. Every source comes from FMHY and has to stay listed there: if FMHY drops one, Hydrant locks it until it's back. Each has its own file in [the code](crates/hydrant/src) for anyone to check, and can be turned on or off.
- **Faster downloads.** Hydrant keeps every connection busy and uses as many as the host allows, so fast lines actually get used. If a connection drops or gets stuck, the others take over its part instead of the download stalling. You can switch back to Hydra's downloader in settings.
- **More downloads work.** More file hosts, and games that come in several parts.
- **Steam on game pages.** Reviews, live player counts and a link to the store.
- **Make it yours.** Pick your own keyboard shortcuts and hide the parts of Hydra you never use.
- **No usage analytics.**

Hydrant has its own section in the settings, with three pages: Sources & downloads, Interface and Keybinds. There you can switch a change off to get the original back.

## Get it

Get the file for your system from [Releases](https://github.com/nodebil/hydrant/releases). After that, it updates itself, and your library and settings stay.

- **Windows 10 and 11:** download the zip, unzip it anywhere and run `Hydrant.exe`. The app isn't signed, so Windows may warn you the first time.
- **Linux:** download the AppImage, allow it to run (`chmod +x Hydrant-*.AppImage`) and open it. It needs a system from about 2024 or newer, such as Ubuntu 24.04.

Both need a 64-bit (x86-64) computer.

<details>
<summary><b>Windows games don't start on Ubuntu?</b></summary>

Since 24.04, Ubuntu blocks the sandbox that Proton runs games in. Ubuntu has its own rule that allows it, but it's off by default. These commands turn it on, and you only need them once:

```bash
sudo apt install apparmor-profiles
sudo ln -s /usr/share/apparmor/extra-profiles/bwrap-userns-restrict /etc/apparmor.d/
sudo apparmor_parser -r /etc/apparmor.d/bwrap-userns-restrict
```

Any program can then use `bwrap` to make a sandbox, but what runs inside gets no extra rights. The rest of Ubuntu's protection stays on. To undo it:

```bash
sudo apparmor_parser -R /etc/apparmor.d/bwrap-userns-restrict
sudo rm /etc/apparmor.d/bwrap-userns-restrict
```

Don't run Hydrant itself with `sudo`.
</details>

## Good to know

- **You can keep Hydra.** The two run separately, and Hydrant copies your Hydra library on its first start.
- **Your account is still a Hydra account.** Profiles, achievements and Hydra Cloud are Hydra's services, under [their terms](https://github.com/hydralauncher/hydra-legal/blob/main/terms-of-use.md).
- **The Hydra team has nothing to do with this.** If something breaks in Hydrant, [tell me](https://github.com/nodebil/hydrant/issues), not them.
- **Nobody checks the downloads.** What you download, and whether you're allowed to, is up to you.

<details>
<summary><b>Where does the name come from?</b></summary>

The [Hydra](https://en.wikipedia.org/wiki/Lernaean_Hydra) is a water monster from Greek myth. A [hydrant](https://en.wikipedia.org/wiki/Fire_hydrant) is where you plug in when you need the water. Both words go back to the Greek for water.

Or I just stuck "nt" on the end of "Hydra" and thought it was funny. It's one of the two.

</details>

<details>
<summary><b>Building it yourself</b></summary>

Copy `.env.example` to `.env`, fill in the API addresses, and follow [docs/development.md](docs/development.md). The steps are the same as Hydra's.

Most of Hydrant's own code is in [`crates/hydrant`](crates/hydrant). To add a source, read the notes at the top of [`sources.rs`](crates/hydrant/src/sources.rs).
</details>

## License

Hydrant is a modified version of Hydra, copyright Los Broxas, under the same [Apache License 2.0 with the Commons Clause](LICENSE): use it, change it, share it, but don't sell it. The changes are in this repository's commit history, and [NOTICE](NOTICE) lists the parts under other licenses. Hydra's name and logo belong to the Hydra team.
