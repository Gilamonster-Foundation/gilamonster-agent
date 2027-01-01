# Share a session

`gila code` can share the session you are in over [Agent Mesh](https://github.com/Gilamonster-Foundation/agent-mesh), or join one shared by another machine. Another gila, newt or an AgentMesh app can be at the other end.

Only your own devices can connect, which each proves with your operator key:

- **Another computer** needs a copy of `~/.newt/identity.pem` from the first one. Keep that file private: whoever has it can act as you.
- **A phone** keeps its own key and gets a certificate from yours. Enroll it as its app describes. Never copy `identity.pem` to it.

## Share

1. In `gila code`, run `/dock server`. It prints an address and a key for this session.
2. On the other device, run `/dock client` to see its key and six words. A phone app shows them on its own screen.
3. Approve the device in a second terminal:

   ```bash
   gila dock approve <device-key> --name phone
   ```

   Compare the six words before you answer yes.
4. A computer that joins approves the server's key the same way, because each side approves the other.
5. On the other device, run `/dock client <key>@<ip>:<port>`, or add that address in the app.

`/dock view` shows the conversation and `/dock send <prompt>` sends a prompt. `/dock stop` ends sharing. Only the current session is shared, not your other conversations.

## Watch several machines

One gila can show the sessions of several machines side by side:

1. Share a session on each machine with `/dock server`.
2. Approve each of them here: `gila dock approve <key> --name desk --allow-prompts`. Without `--allow-prompts` you can only read.
3. `gila dock key` shows the key of this gila. Approve it once per machine, there.
4. Open them, with one `--dock` for each address:

   ```bash
   gila cockpit --dock <key>@<ip>:<port> --dock <key>@<ip>:<port>
   ```

Each machine gets a pane. Type a prompt and press Enter to send it to the session on screen. PageUp and PageDown scroll. If a machine shares more than one open session, Tab shows the next one.

`gila matrix` takes the same `--dock` addresses and lists the sessions beside your helpers, for reading.

A machine that stops answering is marked offline with the time it last answered. What you see of it is from then. gila keeps trying it. When you revoke a machine with `gila dock revoke`, its pane closes.

Only one gila on a machine can dock others at a time. A phone isn't passed on: it connects to each machine itself.

## What a device may do

| Approval | Read the session | Send prompts |
|---|---|---|
| `gila dock approve <key> --name <name>` | yes | no |
| the same with `--allow-prompts` | yes | yes |

**A prompt from an approved device runs as if you had typed it.** gila doesn't confine its commands, so the device can do anything you can do on this machine.

`gila dock list` shows the approved devices. `gila dock revoke <id>` takes effect at once, also for a connected device. `gila dock revoke --all` removes them all.

Approvals are shared with newt. Where `/dock` mentions `newt dock`, use `gila dock`.
