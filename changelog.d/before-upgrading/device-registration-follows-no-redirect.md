- **A device registered through an address that redirects:** a device's
  registration with its gateway no longer follows a redirect, as
  `swage run`'s requests already did not. A gateway address that answers
  with one, such as a proxy sending `http://` on to `https://`, now fails
  registration naming the status it answered. Register the device with
  the address the redirect led to.
