// The landing page's behavior: Zuri highlighting for the code samples,
// the tab sets, the copy buttons, the terminal that plays a project
// from `zuri init` to a shipped executable, and the download table,
// which it fills in from the newest release. Everything here is an
// enhancement. Without it the page shows every sample and every step,
// and every download link leads to the newest release on GitHub.

(function () {
  'use strict';

  var reducedMotion = window.matchMedia('(prefers-reduced-motion: reduce)').matches;

  // Highlighting

  var KEYWORDS = new Set([
    'and', 'as', 'break', 'catch', 'class', 'const', 'continue', 'def', 'do',
    'echo', 'else', 'false', 'for', 'if', 'import', 'in', 'iter', 'nil', 'or',
    'parent', 'raise', 'return', 'self', 'static', 'true', 'using', 'var',
    'when', 'while',
  ]);

  var TYPES = new Set([
    'bool', 'bytes', 'dict', 'file', 'function', 'list', 'number', 'range',
    'string',
  ]);

  function escape(text) {
    return text.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
  }

  function span(kind, text) {
    return '<span class="' + kind + '">' + escape(text) + '</span>';
  }

  // A string literal, with each `${...}` inside it highlighted as code.
  function stringLiteral(source, start) {
    var quote = source[start];
    var i = start + 1;
    var out = '';
    var run = quote;

    while (i < source.length && source[i] !== quote) {
      if (source[i] === '\\') {
        run += source.slice(i, i + 2);
        i += 2;
        continue;
      }

      if (source[i] === '$' && source[i + 1] === '{') {
        var depth = 1;
        var j = i + 2;

        while (j < source.length && depth > 0) {
          if (source[j] === '{') {
            depth++;
          } else if (source[j] === '}') {
            depth--;
          }

          j++;
        }

        out += span('zs', run) + span('zk', '${') + highlight(source.slice(i + 2, j - 1)) + span('zk', '}');
        run = '';
        i = j;
        continue;
      }

      run += source[i];
      i++;
    }

    run += source[i] || '';

    return { html: out + span('zs', run), end: i + 1 };
  }

  function highlight(source) {
    var out = '';
    var i = 0;

    while (i < source.length) {
      var c = source[i];
      var rest = source.slice(i);
      var m;

      if (c === '#') {
        var end = source.indexOf('\n', i);
        end = end < 0 ? source.length : end;
        out += span('zc', source.slice(i, end));
        i = end;
      } else if (c === "'" || c === '"') {
        var literal = stringLiteral(source, i);
        out += literal.html;
        i = literal.end;
      } else if ((m = /^@[A-Za-z_]\w*/.exec(rest))) {
        out += span('zd', m[0]);
        i += m[0].length;
      } else if (c === '@') {
        out += span('zk', c);
        i++;
      } else if ((m = /^(0x[0-9a-fA-F]+|\d+(\.\d+)?)/.exec(rest)) && !/\w/.test(source[i - 1] || '')) {
        out += span('zn', m[0]);
        i += m[0].length;
      } else if ((m = /^[A-Za-z_]\w*/.exec(rest))) {
        var word = m[0];
        var next = source.slice(i + word.length).match(/^\s*\(/);

        if (KEYWORDS.has(word)) {
          out += span('zk', word);
        } else if (next) {
          out += span(/^[A-Z]/.test(word) ? 'zt' : 'zf', word);
        } else if (/^[A-Z]/.test(word) || TYPES.has(word)) {
          out += span('zt', word);
        } else {
          out += escape(word);
        }

        i += word.length;
      } else {
        out += escape(c);
        i++;
      }
    }

    return out;
  }

  document.querySelectorAll('code.zu').forEach(function (block) {
    block.innerHTML = highlight(block.textContent);
  });

  // Tabs

  function select(tab) {
    var list = tab.closest('[role="tablist"]');
    var group = tab.closest('[data-tabs]');

    list.querySelectorAll('[role="tab"]').forEach(function (other) {
      var on = other === tab;
      var panel = document.getElementById(other.getAttribute('aria-controls'));

      other.setAttribute('aria-selected', on ? 'true' : 'false');
      other.tabIndex = on ? 0 : -1;

      if (panel) {
        panel.hidden = !on;
      }

      group.querySelectorAll('[data-for="' + other.getAttribute('aria-controls') + '"]').forEach(function (note) {
        note.hidden = !on;
      });
    });
  }

  document.querySelectorAll('[data-tabs] [role="tablist"]').forEach(function (list) {
    var tabs = Array.prototype.slice.call(list.querySelectorAll('[role="tab"]'));

    tabs.forEach(function (tab, index) {
      tab.addEventListener('click', function () {
        select(tab);
      });

      tab.addEventListener('keydown', function (event) {
        var step = { ArrowRight: 1, ArrowDown: 1, ArrowLeft: -1, ArrowUp: -1 }[event.key];

        if (event.key === 'Home' || event.key === 'End') {
          step = 0;
        }

        if (step === undefined) {
          return;
        }

        event.preventDefault();

        var target = event.key === 'Home' ? tabs[0]
          : event.key === 'End' ? tabs[tabs.length - 1]
          : tabs[(index + step + tabs.length) % tabs.length];

        target.focus();
        select(target);
      });
    });
  });

  // Visitors on Windows see the PowerShell line first.
  if (/Windows/i.test(navigator.userAgent)) {
    document.querySelectorAll('.install [role="tab"][id$="-win-tab"]').forEach(select);
  }

  // Copy buttons

  function copyText(text) {
    if (navigator.clipboard && window.isSecureContext) {
      return navigator.clipboard.writeText(text);
    }

    return new Promise(function (resolve, reject) {
      var area = document.createElement('textarea');

      area.value = text;
      area.setAttribute('readonly', '');
      area.style.position = 'fixed';
      area.style.opacity = '0';
      document.body.appendChild(area);
      area.select();

      try {
        document.execCommand('copy') ? resolve() : reject(new Error('copy refused'));
      } catch (error) {
        reject(error);
      } finally {
        document.body.removeChild(area);
      }
    });
  }

  // Each window of Zuri code gets a button that copies it.
  var COPY_ICON = document.querySelector('.copy') ? document.querySelector('.copy').innerHTML : '';

  document.querySelectorAll('.window').forEach(function (frame) {
    var bar = frame.querySelector('.window-bar');

    if (!bar || !frame.querySelector('code.zu')) {
      return;
    }

    var button = document.createElement('button');

    button.className = 'copy';
    button.type = 'button';
    button.setAttribute('aria-label', 'Copy the code');
    button.innerHTML = COPY_ICON;
    bar.appendChild(button);
  });

  document.querySelectorAll('.copy').forEach(function (button) {
    var label = button.getAttribute('aria-label');

    button.addEventListener('click', function () {
      var code = button.closest('.cmd, .window').querySelector('code').cloneNode(true);

      code.querySelectorAll('.p').forEach(function (prompt) {
        prompt.remove();
      });

      copyText(code.textContent.trim()).then(function () {
        button.classList.add('copied');
        button.setAttribute('aria-label', 'Copied');

        setTimeout(function () {
          button.classList.remove('copied');
          button.setAttribute('aria-label', label);
        }, 1600);
      });
    });
  });

  // Downloads

  var RELEASE = 'https://api.github.com/repos/zuri-lang/zuri/releases/latest';
  var KEPT = 'zuri-latest-release';

  function megabytes(bytes) {
    return (bytes / 1000000).toFixed(1) + ' MB';
  }

  // GitHub answers sixty unauthenticated requests an hour from one
  // address, so what it said is kept for an hour.
  function latestRelease() {
    try {
      var kept = JSON.parse(localStorage.getItem(KEPT));

      if (kept && Date.now() - kept.at < 3600000) {
        return Promise.resolve(kept.release);
      }
    } catch (error) {
      // Nothing kept, or no storage to keep it in.
    }

    return fetch(RELEASE, { headers: { Accept: 'application/vnd.github+json' } })
      .then(function (response) {
        if (!response.ok) {
          throw new Error('GitHub answered ' + response.status);
        }

        return response.json();
      })
      .then(function (body) {
        var release = {
          tag: body.tag_name,
          url: body.html_url,
          published: body.published_at,
          assets: body.assets.map(function (asset) {
            return { name: asset.name, size: asset.size, url: asset.browser_download_url };
          }),
        };

        try {
          localStorage.setItem(KEPT, JSON.stringify({ at: Date.now(), release: release }));
        } catch (error) {
          // It is fetched again next time.
        }

        return release;
      });
  }

  // The build that suits this machine, as far as the browser says.
  // Safari and Firefox report an Intel processor on every Mac, so a Mac
  // is taken to have Apple silicon unless Chromium says otherwise.
  function machine() {
    var agent = navigator.userAgent;
    var hints = navigator.userAgentData;

    if (/iPhone|iPad|Android/.test(agent)) {
      return Promise.resolve(null);
    }

    if (/Windows/.test(agent)) {
      return Promise.resolve('x86_64-pc-windows-msvc');
    }

    if (/Macintosh|Mac OS X/.test(agent)) {
      if (hints && hints.getHighEntropyValues) {
        return hints.getHighEntropyValues(['architecture']).then(function (values) {
          return values.architecture === 'x86' ? 'x86_64-apple-darwin' : 'aarch64-apple-darwin';
        }, function () {
          return 'aarch64-apple-darwin';
        });
      }

      return Promise.resolve('aarch64-apple-darwin');
    }

    if (/Linux|X11/.test(agent)) {
      var arm = /aarch64|arm64/i.test(agent + ' ' + (navigator.platform || ''));

      return Promise.resolve(arm ? 'aarch64-unknown-linux-gnu' : 'x86_64-unknown-linux-gnu');
    }

    return Promise.resolve(null);
  }

  var downloads = document.querySelector('.downloads');

  if (downloads && window.fetch) {
    Promise.all([latestRelease(), machine()]).then(function (found) {
      var release = found[0];
      var mine = found[1];
      var version = release.tag.replace(/^v/, '');
      var platforms = document.querySelector('[data-latest]');

      if (platforms) {
        platforms.textContent = 'Zuri ' + version + ' for Linux and macOS on x86-64 and ARM, and Windows on x86-64.';
      }

      var assets = {};

      release.assets.forEach(function (asset) {
        assets[asset.name] = asset;
      });

      downloads.querySelectorAll('tr[data-target]').forEach(function (row) {
        var target = row.getAttribute('data-target');
        var name = 'zuri-' + version + '-' + target + (/windows/.test(target) ? '.zip' : '.tar.gz');
        var archive = assets[name];
        var sum = assets[name + '.sha256'];

        // A build missing from this release keeps its link to the
        // release page.
        if (!archive) {
          return;
        }

        var link = row.querySelector('[data-archive]');

        link.href = archive.url;
        link.textContent = archive.name;
        row.querySelector('[data-size]').textContent = megabytes(archive.size);

        if (sum) {
          row.querySelector('[data-sum]').href = sum.url;
        }

        if (target === mine) {
          var yours = document.querySelector('[data-yours]');

          row.classList.add('mine');
          yours.querySelector('[data-yours-link]').href = archive.url;
          yours.querySelector('[data-yours-name]').textContent = row.getAttribute('data-name');
          yours.querySelector('[data-yours-file]').textContent = archive.name + ', ' + megabytes(archive.size);
          yours.hidden = false;
        }
      });

      var line = document.querySelector('[data-release]');
      var date = new Date(release.published);
      var notes = document.createElement('a');

      if (line) {
        line.textContent = 'Zuri ' + version + (isNaN(date) ? '' : ', released ' +
          date.toLocaleDateString('en-GB', { day: 'numeric', month: 'long', year: 'numeric' })) + '. ';
        notes.href = release.url;
        notes.textContent = 'Release notes';
        line.appendChild(notes);
      }
    }).catch(function () {
      // The links still lead to the newest release on GitHub.
    });
  }

  // The lifecycle terminal

  document.querySelectorAll('[data-player]').forEach(function (player) {
    var scenes = Array.prototype.slice.call(player.querySelectorAll('.scene'));
    var steps = Array.prototype.slice.call(player.querySelectorAll('.step'));
    var current = 0;
    var timer = null;
    var visible = false;
    var paused = false;

    scenes.forEach(function (scene) {
      var command = scene.querySelector('[data-type]');
      command.dataset.full = command.textContent;
    });

    player.classList.add('live');

    function show(index, typed) {
      clearTimeout(timer);
      current = index;

      player.querySelectorAll('.caret').forEach(function (caret) {
        caret.remove();
      });

      scenes.forEach(function (scene, i) {
        scene.classList.toggle('on', i === index);
      });

      steps.forEach(function (step, i) {
        step.setAttribute('aria-pressed', i === index ? 'true' : 'false');
      });

      var scene = scenes[index];
      var command = scene.querySelector('[data-type]');
      var output = scene.querySelector('[data-out]');
      var full = command.dataset.full;

      if (!typed) {
        command.textContent = full;
        output.style.visibility = 'visible';
        queueNext(scene);
        return;
      }

      var caret = document.createElement('span');
      var shown = 0;

      caret.className = 'caret';
      command.textContent = '';
      command.after(caret);
      output.style.visibility = 'hidden';

      (function type() {
        shown++;
        command.textContent = full.slice(0, shown);

        if (shown < full.length) {
          timer = setTimeout(type, 26 + Math.random() * 40);
          return;
        }

        timer = setTimeout(function () {
          caret.remove();
          output.style.visibility = 'visible';
          queueNext(scene);
        }, 380);
      })();
    }

    // Longer output stays up longer, so it can be read.
    function queueNext(scene) {
      if (reducedMotion || paused) {
        return;
      }

      var lines = scene.querySelector('[data-out]').textContent.split('\n').length;

      timer = setTimeout(function () {
        if (visible) {
          show((current + 1) % scenes.length, true);
        } else {
          paused = true;
        }
      }, 1600 + lines * 260);
    }

    steps.forEach(function (step, index) {
      step.addEventListener('click', function () {
        paused = false;
        show(index, false);
      });
    });

    if (reducedMotion || !('IntersectionObserver' in window)) {
      show(0, false);
      return;
    }

    new IntersectionObserver(function (entries) {
      visible = entries[0].isIntersecting;

      if (visible && (paused || timer === null)) {
        paused = false;
        show(timer === null ? 0 : current, timer === null);
      }
    }, { threshold: 0.35 }).observe(player);
  });
})();
