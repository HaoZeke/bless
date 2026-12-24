;; Batch export org-mode files to RST for Sphinx
;; Usage: emacs --batch -l docs/export.el

;; Setup Package Manager (to fetch ox-rst automatically)
(require 'package)
(add-to-list 'package-archives '("melpa" . "https://melpa.org/packages/") t)
(package-initialize)

;; Ensure ox-rst is present
(unless (package-installed-p 'ox-rst)
  (package-refresh-contents)
  (package-install 'ox-rst))

(require 'ox-rst)

(defun bless-manual-link (text backend _info)
  "Keep links between Org chapters on the published HTML pages."
  (if (eq backend 'rst)
      (replace-regexp-in-string
       "<\\([[:alnum:]_./-]+\\)\\.rst\\(#[^>]+\\)?>" "<\\1.html\\2>" text)
    text))

(add-to-list 'org-export-filter-link-functions #'bless-manual-link)
(require 'ox-publish)

;; Concurrent manual builds keep independent publication caches.
(setq org-publish-timestamp-directory
      (expand-file-name "build/org-timestamps/" (file-name-directory load-file-name)))

;; Define the Publishing Project
(setq org-publish-project-alist
      '(("sphinx-rst"
         :base-directory "./docs/orgmode/"
         :base-extension "org"
         :publishing-directory "./docs/source/"
         :publishing-function org-rst-publish-to-rst
         :recursive t
         :headline-levels 4
         :with-toc nil
         :section-numbers nil)))

;; Run the publish
(org-publish "sphinx-rst" t)
