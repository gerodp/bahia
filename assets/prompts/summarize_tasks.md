${me} wants a quick review of the work on the desk, to close what can be closed. Make it a table in a Markdown document of the artifacts library:

1. Ask ${me} which items to look at, with the AskUserQuestion tool: one question, two options, and wait for the answer.
   - **Only in progress**: what is open on the board: IN PROGRESS, WAITING FOR YOU and TODO.
   - **In progress and done**: that, and DONE without what ${me} cleared from the list.
   PARKED is left out in both: ${me} set it aside.
2. Run `bahia list --json`. Open items are in `todo` and `review`; `done` holds the done ones that were not cleared.
3. For each item, read `bahia show N`, and for a task also `bahia task tail N --lines 30`. Read nothing else unless an item cannot be judged without it.
4. Give each item:
   - **Risk**: a pull request's is the one its review gave (`risk`). For anything else, judge it: high if it touches production, security, data or money, or blocks others; low if it is a draft, docs or an experiment; medium otherwise.
   - **Priority**: P0 (today), P1 (this week), P2 (when there is time), P3 (can be closed or dropped now).
   - **Comments**: one or two sentences: where it stands, what is missing, and whether it can be closed now and how (Done, Discard, publish its review). Say when a risk or priority is your estimate and why.
5. Write the document in the language whose code is `${language}`:
   - A title with today's date (dd/mm/yyyy) and which items it covers.
   - One table, sorted by risk (high, medium, low, none) and then by priority, with the columns: Priority, Risk, # (the item's number), Item (its kind and title), Project, Status, Updated (dd/mm/yyyy HH:MM), Comments.
   - After the table, the numbers of the items that can be closed now.
6. Keep it with `bahia artifacts write${project_option} --path coordination/task-summary-<dd-mm-yyyy-HHMM>.md --title "…" <<'EOF'`, the document, and `EOF` on a line of its own.
7. Tell ${me} the path it printed (${me} can click it to open the document), how many items there are of each priority, and which can be closed now. Close, discard or answer nothing yourself.
