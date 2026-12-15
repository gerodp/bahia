# Artifacts

Files a session leaves for you, such as a diagram, a plan or a table, and the library where you keep the ones worth keeping.

## In an item

- **Where sessions write them:** in `.bahia-artifacts/` inside their checkout (existing tasks with a legacy `.deskhand-artifacts/` folder are still listed and readable as a fallback). The desk adds `.bahia-artifacts/` to the repository's `.git/info/exclude`, so they are never work to commit. Review sessions can write there and nowhere else. A task's session (Claude Code or Antigravity) that writes a document (HTML, Markdown, PDF or SVG) outside its checkout, in `/tmp` or another external folder, is stopped by a hook (`bahia artifact-guard`) and told to write it in `.bahia-artifacts/`, or in the project's library when you asked to keep it; anything inside its checkout is its own, part of the change or not. The hook sees the Write / `write_file` tool only, not a file a shell command makes. Pages a Claude Code session leaves in its scratchpad show too, under `scratchpad/`, and artifacts an Antigravity session writes in its conversation brain directory (`~/.gemini/antigravity-cli/brain/<conversationId>/` and `scratch/`) show under `antigravity/`.
- **Tabs in the panel:** HTML, Markdown, PDF, SVG and PNG files open as tabs beside the item. Other files can be downloaded. **Close**, on the file's toolbar, closes it even when its tab is scrolled out of a narrow strip. **Maximize** puts the file over the whole window, the coordination's files too; **Restore**, or Esc outside the file, brings it back. Text selected in a Markdown or HTML file goes to the item's session with a right click (**Send to session**, see [Tasks](tasks.md)).
- **Paths you can click:** in a session's terminal (a task's, a review's or the coordination's), the path of a file the desk shows is a link: one in the item's `.bahia-artifacts/` (relative or absolute), a page of its Claude Code scratchpad, an Antigravity brain artifact, or a legacy `.deskhand-artifacts/` file opens as a tab, and one in the artifacts library opens on the Artifacts page, in a new tab (in the coordination's chat, a file it wrote opens in its bar). A path cut at the terminal's edge onto the next rows is still one link. Any other path stays text: the desk serves no other file.
- **Sandboxed:** an artifact was written by an agent that may have read untrusted content, so it is served in a sandbox with an opaque origin. It cannot reach the desk or its API, and has no network except the public CDNs that diagram libraries load from (jsdelivr, unpkg, cdnjs).
- **Listed with when it changed:** the item's **Artifacts** list has the last changed first, and says when each file last changed: the hour for one of today, the date and the hour for an older one.
- **Kept with the task:** a task whose `.bahia-artifacts/` holds files keeps its worktree when closed, and **Done** warns about artifacts you have not saved to the library.

## The library

Your own artifacts, outside every repository, one folder per project with subfolders as deep as you like (`architecture/`, `features/`, `decisions/`).

- **Save to library**, on an artifact's tab, copies it there with a folder, a title and a note; the tab then says **Saved ✓** and links to it.
- **The Artifacts page** (`/artifacts`) shows each project's library, lets you open each file, change its title, note or folder, and delete it, and picks up files written straight into the folder.
- **Sessions read it:** a task's session is told where its project's library is, reads it for context, and writes there when you ask it to keep something beyond the task.
- **The coordination writes there:** it has no tool that edits files, so it keeps what it writes for you (a summary, a table, a diagram) with `bahia artifacts write`, which only adds a new file to a project's library. Its files are also tabs in a bar under the coordination's head, where they open.
- **Where:** `artifacts/` in the desk's data folder, or the folder in `artifacts.dir`. An `index.json` beside the files keeps the titles, notes and where each came from.
- **Backup:** with a git remote in `artifacts.remote`, the folder becomes a git repository and every change is committed and pushed on each check. It only pushes: nothing is ever pulled, merged or forced. The Artifacts page shows the backup's state.
- `bahia artifacts [--project id] [--json]` lists what is saved. `bahia artifacts write --path folder/name.md [--title …] [--project id]`, in a desk session, keeps what it reads on stdin as a new file there (never over one already there) and prints its path.
