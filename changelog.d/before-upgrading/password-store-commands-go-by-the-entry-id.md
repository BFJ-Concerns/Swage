- **Check that your password store commands go by `SWAGE_LOGIN_ID`.** This
  matters if you gave Swage commands for a password manager of your own while
  running a build from between releases. Swage now saves a replaced login in
  a new entry before it removes the old one. If your commands file a login
  under its name, Swage can no longer replace it there, and says so without
  changing anything. It still reads and removes such a login. Change one in
  your password manager itself, or have all three commands under Settings →
  Logins go by `SWAGE_LOGIN_ID`. Logins you have already stored stay
  readable.
