// The colour theme a person chooses. "system" follows the operating system's
// light or dark setting; the resolved theme is a class on <body>, where every
// colour token is defined for it.

export type ThemeMode = "light" | "dark" | "system";
export type ResolvedTheme = "theme-light" | "theme-dark";
