- Clients that hand back or close a website page with
  `POST /api/browser-pages/{id}/close` now receive 200 with a JSON body
  instead of 204. Show the person when `agent_pictures_withheld` is true.
  The agent can read the page but gets no pictures until it closes.
