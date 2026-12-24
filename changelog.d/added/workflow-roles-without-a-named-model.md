- A workflow's model role may leave out `defaultModel`, and then runs on its
  conversation's model, or on the topic's default model where no conversation
  started the run. Marked `lightWork`, it takes the Light work model first.
  `workerFamily(role)` tells a script which vendor's model a role runs on.
