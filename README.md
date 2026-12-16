<div align="center">

<img src="resources/hydrant-icon.png" width="112" alt="Hydrant's logo, a small fire hydrant"/>

# Hydrant

**[Hydra](https://github.com/hydralauncher/hydra), with a bit added on the end.**

[Download for Windows](https://github.com/nodebil/hydrant/releases) · [Ideas and bugs](https://github.com/nodebil/hydrant/issues)

<img src="docs/hydrant.png" alt="A game page in Hydrant"/>

</div>

<br>

Hydrant is an unofficial fork of the Hydra game launcher. You get all of Hydra 5, more ways to find a game, and a say in how the launcher looks and behaves. When Hydra gets a new version, Hydrant merges it, and new things of its own keep coming in between.

<table>
<tr>
<td width="50%"><img src="docs/hydrant-sources.png" alt="Hydrant sources in a game's download options, with an example result"/></td>
<td width="50%">
<h3>It goes and looks</h3>
Hydra shows you what's in the download lists you added. Open Hydrant sources on any game instead, and each one searches its own site right then. No lists to find, add or keep up to date.
</td>
</tr>
<tr>
<td width="50%">
<h3>Change what you don't like</h3>
Hydrant has its own page in the settings. Pick your keyboard shortcuts, hide the parts of Hydra you never use, or switch a change off to get the original back. More gets added over time.
</td>
<td width="50%"><img src="docs/hydrant-settings.png" alt="The Hydrant page in the settings"/></td>
</tr>
</table>

**Also in here:** Steam reviews and live player counts on game pages, more file hosts, games split into several parts, and no usage analytics.

## Get it

Download the zip from [Releases](https://github.com/nodebil/hydrant/releases), unzip it anywhere and run `Hydrant.exe`. To update, quit Hydrant and replace the folder. Your library and settings stay.

It runs on 64-bit Windows 10 and 11. The app isn't signed, so Windows may warn you the first time.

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
