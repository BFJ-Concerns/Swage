export function findButtonContaining(text: string): HTMLButtonElement | undefined {
  return Array.from(document.querySelectorAll("button")).find(
    (button) => button.textContent?.includes(text),
  );
}

export function buttonContaining(text: string): HTMLButtonElement {
  const button = findButtonContaining(text);
  if (!button) {
    throw new Error(`Button not found containing: ${text}\n${document.body.textContent ?? ""}`);
  }
  return button;
}
