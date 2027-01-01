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

## What a device may do

| Approval | Read the session | Send prompts |
|---|---|---|
| `gila dock approve <key> --name <name>` | yes | no |
| the same with `--allow-prompts` | yes | yes |

**A prompt from an approved device runs as if you had typed it.** gila doesn't confine its commands, so the device can do anything you can do on this machine.

`gila dock list` shows the approved devices. `gila dock revoke <id>` takes effect at once, also for a connected device. `gila dock revoke --all` removes them all.

Approvals are shared with newt. Where `/dock` mentions `newt dock`, use `gila dock`.
