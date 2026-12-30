(() => {
  // Gemini's input area sits under a layout container with pointer-events:
  // none whose inner composer re-enables pointer events (#2083). A real
  // browser routes clicks to the editor and to its Send button, so accept
  // them only on the Gemini origin, only when the element itself computes
  // `auto`, and only for:
  // - the contenteditable textbox, or
  // - the Send message button, when every pointer-inert ancestor is the
  //   `.input-area-container` layout wrapper (live: enabled Send button,
  //   self `auto`, single inert ancestor div.input-area-container), or
  // - the Send message button, when the browser's own hit test at its centre
  //   lands on the button: a redesign may rename the wrapper (#2276), and
  //   the hit test is what a real click would reach.
  const geminiElement = __ELEMENT__;
  if (location.origin !== 'https://gemini.google.com') return false;
  try {
    if (getComputedStyle(geminiElement).pointerEvents !== 'auto') return false;
    if (geminiElement.matches('div[contenteditable="true"][role="textbox"]')) return true;
    if (!geminiElement.matches('button[aria-label="Send message"], button.send-button')) return false;
    let container = false;
    let other = false;
    for (let node = geminiElement.parentElement; node; node = node.parentElement) {
      if (getComputedStyle(node).pointerEvents !== 'none') continue;
      if (node.matches('.input-area-container')) container = true;
      else other = true;
    }
    if (container && !other) return true;
    const box = geminiElement.getBoundingClientRect();
    if (!(box.width > 0 && box.height > 0)) return false;
    const hit = document.elementFromPoint(box.left + box.width / 2, box.top + box.height / 2);
    return !!hit && (hit === geminiElement || geminiElement.contains(hit));
  } catch (_) { return false; }
})()
