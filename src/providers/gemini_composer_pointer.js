(() => {
  // Gemini's input area sits under a layout container with pointer-events:
  // none whose inner composer re-enables pointer events (#2083). A real
  // browser routes clicks to the editor, so accept it only when it is the
  // contenteditable textbox on the Gemini origin and itself computes `auto`.
  // Send controls never match this and keep the strict ancestor rule.
  const geminiEditor = __ELEMENT__;
  if (location.origin !== 'https://gemini.google.com') return false;
  try {
    return geminiEditor.matches('div[contenteditable="true"][role="textbox"]') &&
      getComputedStyle(geminiEditor).pointerEvents === 'auto';
  } catch (_) { return false; }
})()
