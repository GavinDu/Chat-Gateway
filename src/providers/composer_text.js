(editor => {
  // Visible draft text of a rich-text composer, as the editor holds it.
  // Obscura innerText collapses whitespace even under white-space: pre-wrap
  // and separates paragraphs with a blank line, so an exactly retained
  // multi-line or indented prompt never compared equal (independent review
  // 2026-12-11). Honor white-space like a browser, join block children with
  // one newline (one paragraph per prompt line, as rich-text editors store
  // it), and never read hidden text.
  const BLOCK = /^(P|DIV|PRE|LI|UL|OL|BLOCKQUOTE|H[1-6]|SECTION|ARTICLE)$/;
  const hidden = element => {
    if (element.closest('[hidden],[inert],[aria-hidden="true"],script,style,template')) return true;
    const style = getComputedStyle(element);
    return style.display === 'none' || style.visibility === 'hidden' || Number(style.opacity) === 0;
  };
  const text = (node, whiteSpace) => {
    const data = node.data ?? '';
    if (/^(pre|pre-wrap|break-spaces)$/.test(whiteSpace)) return data;
    if (whiteSpace === 'pre-line') return data.replace(/[\t\f\r ]+/g, ' ').replace(/ *\n */g, '\n');
    return data.replace(/[\t\n\f\r ]+/g, ' ');
  };
  const preserved = whiteSpace => /^(pre|pre-wrap|break-spaces)$/.test(whiteSpace);
  const container = (element, whiteSpace) => {
    const parts = [];
    let inline = null;
    // Collapsible whitespace between blocks (markup indentation) is not text.
    const flush = () => {
      if (inline !== null && (preserved(whiteSpace) || inline.trim() !== '')) parts.push(inline);
      inline = null;
    };
    for (const child of element.childNodes) {
      if (child.nodeType === 3) {
        inline = (inline ?? '') + text(child, whiteSpace);
        continue;
      }
      if (child.nodeType !== 1 || hidden(child)) continue;
      const childWhiteSpace = getComputedStyle(child).whiteSpace || whiteSpace;
      if (child.tagName === 'BR') {
        // ProseMirror's placeholder break keeps an empty line selectable;
        // it is not part of the document text.
        // A block's trailing break (Quill's empty line: <p><br></p>) is
        // not rendered as an extra line by browsers either.
        const trailing = BLOCK.test(element.tagName) && !child.nextSibling;
        if (!trailing && !child.classList.contains('ProseMirror-trailingBreak')) inline = (inline ?? '') + '\n';
        continue;
      }
      if (BLOCK.test(child.tagName)) {
        flush();
        parts.push(container(child, childWhiteSpace));
        continue;
      }
      inline = (inline ?? '') + container(child, childWhiteSpace);
    }
    if (parts.length) flush();
    else if (inline !== null) parts.push(inline);
    return parts.join('\n');
  };
  if (!editor || hidden(editor)) return '';
  const whiteSpace = getComputedStyle(editor).whiteSpace || 'normal';
  const value = container(editor, whiteSpace);
  // Collapsible whitespace at the edges is not rendered.
  return preserved(whiteSpace)
    ? value
    : value.replace(/ +/g, ' ').replace(/ *\n */g, '\n').replace(/^[ \n]+|[ \n]+$/g, '');
})
