Call the tool ${tool} exactly once, with exactly these arguments, copied verbatim (keep every character of `message`, including line breaks):

${fence}json
${arguments}
${fence}

Do nothing else: no other tool, no changes to the text.

Then report: `ok` (true only if the tool call succeeded), `permalink` (a link to the message or draft if the result gives one, else empty), `message_ts` (if the result gives one, else empty), `error` (the error text if it failed, else empty).
