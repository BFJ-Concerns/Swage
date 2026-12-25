- A model's prices under `[pricing.models.<model id>]` can name what
  cached input costs: `cache_read_price_per_mtok`,
  `cache_write_price_per_mtok` and `cache_write_long_price_per_mtok`, in
  microcents for a million tokens. A turn's cost prices the input its
  provider's cache served and stored at them; a price left out prices that
  input as any other.
