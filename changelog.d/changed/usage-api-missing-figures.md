- The operator usage API gives `null` for a token count that is missing from
  any run it adds up, where it used to give zero for that run. The new
  `known_input_tokens`, `known_output_tokens` and `known_cost_microcents` add
  up what is known. A schedule's totals are `null` if one of its runs has lost
  its turn, and `run_count` includes that run.
