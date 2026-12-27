//! Set-of-Mark (SoM) browser overlay annotation script.

use std::sync::LazyLock;

use super::FRAME_HELPERS_JS;

/// Maximum number of Set-of-Mark badges drawn on a single viewport capture.
const MAX_SOM_MARKS: usize = 80;

/// JavaScript that draws non-occluding Set-of-Mark (SoM) outlines and compact
/// numeric pills over visible interactive elements.
///
/// Security invariant: for any editable element (`input`, `textarea`, `select`,
/// `[contenteditable]`, or editable ARIA roles), labels read ONLY static
/// non-value metadata (`aria-label`, non-editable `aria-labelledby`, `<label>`,
/// `placeholder`, `title`, `name`) and NEVER read `.value`, `.innerText`, or
/// `.textContent`.
pub(super) static SOM_ANNOTATE_SCRIPT: LazyLock<String> = LazyLock::new(|| {
    let helpers = FRAME_HELPERS_JS.as_str();
    format!(
        r#"(function () {{
{helpers}
  var maxMarks = {MAX_SOM_MARKS};
  var vpW = window.innerWidth || (document.documentElement && document.documentElement.clientWidth) || 0;
  var vpH = window.innerHeight || (document.documentElement && document.documentElement.clientHeight) || 0;
  if (vpW <= 0 || vpH <= 0 || !document.documentElement) return {{ ok: true, marks: [] }};

  var norm = function (s) {{
    return String(s === null || s === undefined ? '' : s).replace(/\s+/g, ' ').trim();
  }};
  var interactiveRoles = {{
    button: 1, link: 1, textbox: 1, searchbox: 1, checkbox: 1, radio: 1,
    switch: 1, combobox: 1, listbox: 1, option: 1, menuitem: 1,
    menuitemcheckbox: 1, menuitemradio: 1, tab: 1, slider: 1, spinbutton: 1, treeitem: 1
  }};
  var editableRoles = {{
    textbox: 1, searchbox: 1, combobox: 1, spinbutton: 1
  }};
  var isEditable = function (el, tag) {{
    if (tag === 'input' || tag === 'textarea' || tag === 'select') return true;
    if (el.isContentEditable) return true;
    var ce = el.getAttribute && el.getAttribute('contenteditable');
    if (ce !== null && ce !== undefined && norm(ce).toLowerCase() !== 'false') return true;
    var r = norm(el.getAttribute && el.getAttribute('role')).toLowerCase();
    return Boolean(r && editableRoles[r]);
  }};
  var safeStaticText = function (root) {{
    if (!root) return '';
    var out = [];
    var walk = function (node) {{
      if (!node) return;
      if (node.nodeType === 3) {{
        var txt = norm(node.nodeValue);
        if (txt) out.push(txt);
        return;
      }}
      if (node.nodeType !== 1) return;
      var cTag = node.tagName ? node.tagName.toLowerCase() : '';
      if (cTag === 'script' || cTag === 'style' || cTag === 'noscript' || cTag === 'option' || cTag === 'optgroup') return;
      if (node.hasAttribute && (node.hasAttribute('data-da-screenshot-mask') || node.hasAttribute('data-da-som-badge') || node.hasAttribute('data-da-screenshot-mask-layer'))) return;
      if (isEditable(node, cTag)) return;
      if (node.shadowRoot) {{
        var sKids = node.shadowRoot.childNodes;
        for (var s = 0; s < sKids.length; s++) walk(sKids[s]);
      }}
      var kids = node.childNodes;
      for (var k = 0; k < kids.length; k++) walk(kids[k]);
    }};
    walk(root);
    return norm(out.join(' '));
  }};
  var inferredRole = function (el, tag) {{
    var explicit = norm(el.getAttribute && el.getAttribute('role')).toLowerCase();
    if (explicit) return explicit;
    if (tag === 'button' || tag === 'summary') return 'button';
    if (tag === 'a') return 'link';
    if (tag === 'textarea') return 'textbox';
    if (tag === 'select') return 'combobox';
    if (tag === 'input') {{
      var ty = norm(el.type || 'text').toLowerCase();
      if (ty === 'checkbox') return 'checkbox';
      if (ty === 'radio') return 'radio';
      if (ty === 'search') return 'searchbox';
      if (ty === 'number') return 'spinbutton';
      if (ty === 'range') return 'slider';
      if (ty === 'submit' || ty === 'button' || ty === 'reset') return 'button';
      return 'textbox';
    }}
    if (el.isContentEditable) return 'textbox';
    return 'button';
  }};
  var isInteractive = function (el, tag, win) {{
    if (!el || el.nodeType !== 1) return false;
    if (el.hasAttribute('data-da-screenshot-mask') || el.hasAttribute('data-da-som-badge') || el.hasAttribute('data-da-screenshot-mask-layer')) return false;
    if (tag === 'button' || tag === 'select' || tag === 'textarea' || tag === 'summary') return true;
    if (tag === 'a' && el.hasAttribute('href')) return true;
    if (tag === 'input' && norm(el.type || 'text').toLowerCase() !== 'hidden') return true;
    if (el.isContentEditable) return true;
    var role = norm(el.getAttribute('role')).toLowerCase();
    if (role && interactiveRoles[role]) return true;
    if (el.hasAttribute('onclick')) return true;
    var ti = el.getAttribute('tabindex');
    if (ti !== null && ti !== '' && parseInt(ti, 10) >= 0) return true;
    return false;
  }};
  var safeLabel = function (el, tag, editable) {{
    var aria = norm(el.getAttribute('aria-label'));
    if (aria) return aria.slice(0, 64);
    var labelledBy = norm(el.getAttribute('aria-labelledby'));
    if (labelledBy && el.ownerDocument) {{
      var parts = [];
      var ids = labelledBy.split(' ');
      for (var i = 0; i < ids.length; i++) {{
        var refEl = el.ownerDocument.getElementById(ids[i]);
        if (refEl) {{
          var lt = safeStaticText(refEl);
          if (lt) parts.push(lt);
        }}
      }}
      if (parts.length > 0) return parts.join(' ').slice(0, 64);
    }}
    if (el.labels && el.labels.length > 0) {{
      var lparts = [];
      for (var j = 0; j < el.labels.length; j++) {{
        var ltxt = safeStaticText(el.labels[j]);
        if (ltxt) lparts.push(ltxt);
      }}
      if (lparts.length > 0) return lparts.join(' ').slice(0, 64);
    }}
    var ph = norm(el.getAttribute('placeholder'));
    if (ph) return ph.slice(0, 64);
    var title = norm(el.getAttribute('title'));
    if (title) return title.slice(0, 64);
    if (editable) {{
      return norm(el.getAttribute('name')).slice(0, 64);
    }}
    return safeStaticText(el).slice(0, 64);
  }};

  var marks = [];
  var collectDoc = function (doc, ox, oy, sx, sy, clip) {{
    if (marks.length >= maxMarks) return;
    var win = doc.defaultView || window;
    var all = collectDeepElements(doc);
    for (var i = 0; i < all.length && marks.length < maxMarks; i++) {{
      var el = all[i];
      var tag = el.tagName ? el.tagName.toLowerCase() : '';
      if (tag === 'iframe' || tag === 'frame') {{
        var childDoc = null;
        try {{
          childDoc = el.contentDocument;
          if (childDoc) void childDoc.URL;
        }} catch (e) {{
          childDoc = null;
        }}
        if (childDoc && childDoc.documentElement) {{
          var fr = el.getBoundingClientRect();
          if (fr.width > 0 && fr.height > 0) {{
            var fcs = win.getComputedStyle(el);
            var bl = el.clientLeft || parseFloat(fcs.borderLeftWidth) || 0;
            var bt = el.clientTop || parseFloat(fcs.borderTopWidth) || 0;
            var pl = parseFloat(fcs.paddingLeft) || 0;
            var pt = parseFloat(fcs.paddingTop) || 0;
            var childOx = ox + (fr.left + bl + pl) * sx;
            var childOy = oy + (fr.top + bt + pt) * sy;
            var childClip = {{
              left: clip ? Math.max(clip.left, childOx) : childOx,
              top: clip ? Math.max(clip.top, childOy) : childOy,
              right: clip ? Math.min(clip.right, ox + fr.right * sx) : (ox + fr.right * sx),
              bottom: clip ? Math.min(clip.bottom, oy + fr.bottom * sy) : (oy + fr.bottom * sy)
            }};
            if (childClip.right > childClip.left && childClip.bottom > childClip.top) {{
              collectDoc(childDoc, childOx, childOy, sx, sy, childClip);
            }}
          }}
        }}
        continue;
      }}
      if (!isInteractive(el, tag, win)) continue;
      var cs = win.getComputedStyle(el);
      if (!cs || cs.display === 'none' || cs.visibility === 'hidden' || parseFloat(cs.opacity) === 0) continue;
      var r = el.getBoundingClientRect();
      if (!r || r.width < 4 || r.height < 4) continue;
      var left = ox + r.left * sx;
      var top = oy + r.top * sy;
      var right = ox + r.right * sx;
      var bottom = oy + r.bottom * sy;
      if (clip) {{
        left = Math.max(left, clip.left);
        top = Math.max(top, clip.top);
        right = Math.min(right, clip.right);
        bottom = Math.min(bottom, clip.bottom);
      }}
      left = Math.max(0, left);
      top = Math.max(0, top);
      right = Math.min(vpW, right);
      bottom = Math.min(vpH, bottom);
      var w = right - left;
      var h = bottom - top;
      if (w < 4 || h < 4) continue;

      var editable = isEditable(el, tag);
      var id = marks.length + 1;
      marks.push({{
        id: id,
        role: inferredRole(el, tag),
        label: safeLabel(el, tag, editable),
        x: Math.round(left * 100) / 100,
        y: Math.round(top * 100) / 100,
        width: Math.round(w * 100) / 100,
        height: Math.round(h * 100) / 100
      }});
    }}
  }};

  collectDoc(document, 0, 0, 1, 1, null);

  var createHtmlEl = function (tag) {{
    return document.createElementNS
      ? document.createElementNS('http://www.w3.org/1999/xhtml', tag)
      : document.createElement(tag);
  }};
  var root = document.documentElement;
  for (var m = 0; m < marks.length; m++) {{
    var mark = marks[m];
    var box = createHtmlEl('div');
    box.setAttribute('data-da-som-badge', '');
    box.style.cssText = 'position:fixed!important;inset:auto!important;box-sizing:border-box!important;display:block!important;visibility:visible!important;left:' + mark.x + 'px!important;top:' + mark.y + 'px!important;width:' + mark.width + 'px!important;height:' + mark.height + 'px!important;border:1.5px solid #e11d48!important;background:transparent!important;padding:0!important;margin:0!important;z-index:2147483647!important;pointer-events:none!important;';
    root.appendChild(box);

    var pillTop = mark.y >= 14 ? (mark.y - 13) : (mark.y + mark.height + 1 <= vpH - 13 ? mark.y + mark.height + 1 : 0);
    var pillLeft = Math.max(0, Math.min(vpW - 22, mark.x));
    var pill = createHtmlEl('div');
    pill.setAttribute('data-da-som-badge', '');
    pill.textContent = String(mark.id);
    pill.style.cssText = 'position:fixed!important;inset:auto!important;box-sizing:border-box!important;display:block!important;visibility:visible!important;left:' + pillLeft + 'px!important;top:' + pillTop + 'px!important;padding:0 2px!important;margin:0!important;border:1px solid #9f1239!important;background:#fef08a!important;color:#000000!important;font:700 10px/11px monospace!important;z-index:2147483647!important;pointer-events:none!important;white-space:nowrap!important;';
    root.appendChild(pill);
  }}
  return {{ ok: true, marks: marks }};
}})()"#
    )
});
