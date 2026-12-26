- **Update API clients that use a website's page for a person.**
  `POST /api/browser-pages/{id}/input` now answers 200 with a body saying
  how many of the inputs the page took, and why it stopped where it did
  not take them all. It used to answer 204 with no body. Answering a
  website's message now needs the message's `id`, which the page's view
  gives. An agent's request that you sign in can no longer be approved as
  other questions are: hand the page back instead.
