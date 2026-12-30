- **Check custom skills, plugins and hooks that recognise workflow calls.**
  Agents now call `workflow_run`, `workflow_scripts`, `workflow_inspect`
  and `workflow_control`. A hook that checks a call's name or arguments
  must recognise the new calls too. Existing calls, tool lists and rules
  can keep their old names. To grant access to workflows across topics or
  let an agent answer on your behalf, name `workflow` or
  `workflow_question` respectively. Neither comes with `*`.
