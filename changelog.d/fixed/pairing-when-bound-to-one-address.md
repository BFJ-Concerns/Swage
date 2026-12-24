- `swage gateway pair` works on a gateway bound to one address of its
  machine where the system changes the address its own connections come from,
  as Docker does for its bridge address, `172.17.0.1`. The gateway took its
  own machine for another one and refused it a code. A refusal now says where
  a code comes from and which address the request came from.
