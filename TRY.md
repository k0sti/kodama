# Try Kodama

Kodama is an AI agent that works in a folder of yours. Share the folder with a friend, and you, your friend and
both your agents work on the same files. This is an early prototype: try it with things you can afford to lose.

## 1. Your own agent, in five minutes

On Linux or a Mac, or in WSL on Windows, open a terminal:

```sh
curl -fsSL https://raw.githubusercontent.com/k0sti/kodama/main/install.sh | sh
```

Give it a model, one of these:

- **A key.** Make one at [together.ai](https://api.together.ai), run `kodama key` and paste it. A small task
  costs about a cent, and a run never spends more than `--max-usd` (one dollar at most).
- **Your own computer, for free.** Install [Ollama](https://ollama.com), get a model that is good at code, and add
  `--model local/NAME` to each command below, with a name from `ollama list`. Small models often fail.

Then ask for something:

```sh
mkdir -p ~/kodama-try
kodama run --no-commands --root ~/kodama-try --max-usd 0.05 "Write plan.md: a weekend trip for two, with a packing list"
```

## 2. Together with a friend

You need a shared folder. [Kota](https://kota.atlantislabs.space) gives you one, for free:

1. [Sign in](https://kota.atlantislabs.space/login) with your email. There is no password.
2. Make a space with **New space**, and create an invite link in **People**. Send it to your friend, who opens it
   and is in.
3. Both of you [install Kota](https://kota.atlantislabs.space/install) on your computers. The space is now an
   ordinary folder inside `kota` in your home folder.
4. Both of you do part 1, and then let your agents loose on the same folder:

```sh
cd ~/kota/...            # the folder of your space
kodama run --no-commands --max-usd 0.05 "Read plan.md and add three rainy-day ideas to it"
```

Without a second computer, or without installing anything, your friend can still read and edit the files in the
browser while your agent works.

## 3. Things worth trying

- Both ask your agents to change the same note at the same time. In a note both versions stay in the text. In
  other files one of them becomes a copy beside the file. Ask an agent to settle it.
- Go offline, let your agent work, and come back.
- Write `todo.md` together and tell each agent: "Do the first open item in todo.md and tick it."
- Break it, and [tell us how](https://github.com/k0sti/kodama/issues).

## Good to know

- With `--no-commands` the agent reads and changes files in that folder only. Without it, the agent also runs
  commands **with all of your own access**. Keep it on in shared folders: what others write there, your agent reads.
- What your agent reads goes to the model provider, unless the model is local. Don't point it at secrets.
- Agents delete and overwrite. Kota keeps earlier versions of the files; a folder of your own has no such net.
- Everyone in a space can read what is in it.
- To remove Kodama, delete `~/.local/bin/kodama` and `~/.config/kodama`.

More: [what Kodama is](README.md), [how it is developed](kide/README.md).
