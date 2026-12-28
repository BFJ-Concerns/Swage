- **Update API clients that use a website's page for a person.** `POST
  /api/browser-pages/{id}/input` now answers 200 with a body, where it used
  to answer 204 with none. An input the page refuses used to be a 422 and is
  now a 200 as well, so read `stopped`, which gives the reason, and `done`,
  which says how many inputs the page took in full. Where the next one is a
  `text`, `typed` says how many of its characters, counted as Unicode code
  points, the page took as well: to go on, send only the rest of that text,
  or those characters are typed twice. Answering a website's message
  now needs the message's `id`, which the page's view gives. An agent's
  request that you sign in can no longer be approved as other questions are:
  hand the page back, with `POST /api/browser-pages/{id}/close` and
  `"finished": true`. That is refused with 422 while the website is showing
  a message or has a window of its own open.
