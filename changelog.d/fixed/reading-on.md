- An agent reading on in saved output can follow the next call across
  whole characters, even with a small output limit. Swage keeps a way to
  look without asking where the machine allows it, and leaves a plugin’s
  own data alone when it looks like a call to read on.
