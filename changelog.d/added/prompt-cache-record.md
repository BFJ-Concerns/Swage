- `GET /api/operator/prompt-cache` reads the record of prompt-cache use by
  provider and model: input served and written, how often a cache served
  a call, served only part of it, missed or lapsed, the request part
  where a changed opening first differed, and the longest wait a cache
  still served.
