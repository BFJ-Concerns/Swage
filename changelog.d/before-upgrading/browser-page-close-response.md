- **Check clients that call `POST /api/browser-pages/{id}/close`.** On
  success expect 200 with a JSON body in place of 204. When returning a page
  to an agent, show a warning if `agent_pictures_withheld` is true. The agent
  can still read text but cannot receive pictures until that page closes.
