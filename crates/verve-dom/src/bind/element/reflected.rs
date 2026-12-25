//! The content attributes each HTML element interface reflects as properties, and how: the
//! HTML standard's IDL, interface by interface. Where a class has its own accessor for one of
//! these (`input.type`, `a.href`, `canvas.width`), the accessor stands and the entry here only
//! records the attribute's type.

use boa_engine::{Context, JsResult};

use super::reflect::{Enumerated, Reflect, Reflect::*, reflect};

/// The reflected attributes of one interface: each property, its attribute and how they reflect.
type ReflectedList = &'static [(&'static str, &'static str, Reflect)];

/// Puts each interface's reflected attributes on its prototype. Runs after the classes are made
/// with their own accessors, which it leaves in place.
pub fn install(context: &mut Context) -> JsResult<()> {
    for (interface, list) in REFLECTED {
        let prototype = crate::state::class_prototype(context, interface);
        reflect(context, &prototype, list)?;
    }
    Ok(())
}

/// The interfaces, each before those under it: `HTMLElement`'s are every element's.
const REFLECTED: &[(&str, ReflectedList)] = &[
    // ARIA's `ARIAMixin`, on every element: each a `DOMString?`.
    (
        "Element",
        &[
            ("role", "role", NullableText),
            ("ariaAtomic", "aria-atomic", NullableText),
            ("ariaAutoComplete", "aria-autocomplete", NullableText),
            ("ariaBrailleLabel", "aria-braillelabel", NullableText),
            (
                "ariaBrailleRoleDescription",
                "aria-brailleroledescription",
                NullableText,
            ),
            ("ariaBusy", "aria-busy", NullableText),
            ("ariaChecked", "aria-checked", NullableText),
            ("ariaColCount", "aria-colcount", NullableText),
            ("ariaColIndex", "aria-colindex", NullableText),
            ("ariaColIndexText", "aria-colindextext", NullableText),
            ("ariaColSpan", "aria-colspan", NullableText),
            ("ariaCurrent", "aria-current", NullableText),
            ("ariaDescription", "aria-description", NullableText),
            ("ariaDisabled", "aria-disabled", NullableText),
            ("ariaExpanded", "aria-expanded", NullableText),
            ("ariaHasPopup", "aria-haspopup", NullableText),
            ("ariaHidden", "aria-hidden", NullableText),
            ("ariaInvalid", "aria-invalid", NullableText),
            ("ariaKeyShortcuts", "aria-keyshortcuts", NullableText),
            ("ariaLabel", "aria-label", NullableText),
            ("ariaLevel", "aria-level", NullableText),
            ("ariaLive", "aria-live", NullableText),
            ("ariaModal", "aria-modal", NullableText),
            ("ariaMultiLine", "aria-multiline", NullableText),
            ("ariaMultiSelectable", "aria-multiselectable", NullableText),
            ("ariaOrientation", "aria-orientation", NullableText),
            ("ariaPlaceholder", "aria-placeholder", NullableText),
            ("ariaPosInSet", "aria-posinset", NullableText),
            ("ariaPressed", "aria-pressed", NullableText),
            ("ariaReadOnly", "aria-readonly", NullableText),
            ("ariaRelevant", "aria-relevant", NullableText),
            ("ariaRequired", "aria-required", NullableText),
            ("ariaRoleDescription", "aria-roledescription", NullableText),
            ("ariaRowCount", "aria-rowcount", NullableText),
            ("ariaRowIndex", "aria-rowindex", NullableText),
            ("ariaRowIndexText", "aria-rowindextext", NullableText),
            ("ariaRowSpan", "aria-rowspan", NullableText),
            ("ariaSelected", "aria-selected", NullableText),
            ("ariaSetSize", "aria-setsize", NullableText),
            ("ariaSort", "aria-sort", NullableText),
            ("ariaValueMax", "aria-valuemax", NullableText),
            ("ariaValueMin", "aria-valuemin", NullableText),
            ("ariaValueNow", "aria-valuenow", NullableText),
            ("ariaValueText", "aria-valuetext", NullableText),
        ],
    ),
    (
        "HTMLElement",
        &[
            ("title", "title", Text),
            ("lang", "lang", Text),
            ("dir", "dir", Keyword(&DIR)),
            ("autofocus", "autofocus", Flag),
            ("hidden", "hidden", Flag),
            ("inert", "inert", Flag),
            ("accessKey", "accesskey", Text),
            ("enterKeyHint", "enterkeyhint", Keyword(&ENTER_KEY_HINT)),
            ("inputMode", "inputmode", Keyword(&INPUT_MODE)),
            ("nonce", "nonce", Nonce),
            ("autocapitalize", "autocapitalize", Text),
            ("translate", "translate", Flag),
            ("popover", "popover", Keyword(&POPOVER)),
        ],
    ),
    (
        "HTMLMediaElement",
        &[
            ("src", "src", Url),
            ("crossOrigin", "crossorigin", Keyword(&CROSS_ORIGIN)),
            ("preload", "preload", Keyword(&PRELOAD)),
            ("autoplay", "autoplay", Flag),
            ("loop", "loop", Flag),
            ("controls", "controls", Flag),
            ("defaultMuted", "muted", Flag),
            ("loading", "loading", Keyword(&LOADING)),
        ],
    ),
    (
        "HTMLImageElement",
        &[
            ("alt", "alt", Text),
            ("src", "src", Url),
            ("srcset", "srcset", Text),
            ("crossOrigin", "crossorigin", Keyword(&CROSS_ORIGIN)),
            ("useMap", "usemap", Text),
            ("isMap", "ismap", Flag),
            ("width", "width", Unsigned(0)),
            ("height", "height", Unsigned(0)),
            (
                "referrerPolicy",
                "referrerpolicy",
                Keyword(&REFERRER_POLICY),
            ),
            ("decoding", "decoding", Keyword(&DECODING)),
            ("name", "name", Text),
            ("lowsrc", "lowsrc", Url),
            ("align", "align", Text),
            ("hspace", "hspace", Unsigned(0)),
            ("vspace", "vspace", Unsigned(0)),
            ("longDesc", "longdesc", Url),
            ("border", "border", TextOrEmpty),
            ("sizes", "sizes", Text),
            ("loading", "loading", Keyword(&LOADING)),
        ],
    ),
    (
        "HTMLIFrameElement",
        &[
            ("src", "src", Url),
            ("srcdoc", "srcdoc", Text),
            ("name", "name", Text),
            ("allowFullscreen", "allowfullscreen", Flag),
            ("width", "width", Text),
            ("height", "height", Text),
            (
                "referrerPolicy",
                "referrerpolicy",
                Keyword(&REFERRER_POLICY),
            ),
            ("align", "align", Text),
            ("scrolling", "scrolling", Text),
            ("frameBorder", "frameborder", Text),
            ("longDesc", "longdesc", Url),
            ("marginHeight", "marginheight", TextOrEmpty),
            ("marginWidth", "marginwidth", TextOrEmpty),
            ("allow", "allow", Text),
            ("loading", "loading", Keyword(&LOADING)),
        ],
    ),
    (
        "HTMLEmbedElement",
        &[
            ("src", "src", Url),
            ("type", "type", Text),
            ("width", "width", Text),
            ("height", "height", Text),
            ("align", "align", Text),
            ("name", "name", Text),
        ],
    ),
    (
        "HTMLObjectElement",
        &[
            ("data", "data", Url),
            ("type", "type", Text),
            ("name", "name", Text),
            ("useMap", "usemap", Text),
            ("width", "width", Text),
            ("height", "height", Text),
            ("align", "align", Text),
            ("archive", "archive", Text),
            ("code", "code", Text),
            ("declare", "declare", Flag),
            ("hspace", "hspace", Unsigned(0)),
            ("standby", "standby", Text),
            ("vspace", "vspace", Unsigned(0)),
            ("codeBase", "codebase", Url),
            ("codeType", "codetype", Text),
            ("border", "border", TextOrEmpty),
        ],
    ),
    (
        "HTMLParamElement",
        &[
            ("name", "name", Text),
            ("value", "value", Text),
            ("type", "type", Text),
            ("valueType", "valuetype", Text),
        ],
    ),
    (
        "HTMLVideoElement",
        &[
            ("width", "width", Unsigned(0)),
            ("height", "height", Unsigned(0)),
            ("poster", "poster", Url),
            ("playsInline", "playsinline", Flag),
        ],
    ),
    (
        "HTMLSourceElement",
        &[
            ("src", "src", Url),
            ("type", "type", Text),
            ("srcset", "srcset", Text),
            ("sizes", "sizes", Text),
            ("media", "media", Text),
            ("width", "width", Unsigned(0)),
            ("height", "height", Unsigned(0)),
        ],
    ),
    (
        "HTMLTrackElement",
        &[
            ("kind", "kind", Keyword(&TRACK_KIND)),
            ("src", "src", Url),
            ("srclang", "srclang", Text),
            ("label", "label", Text),
            ("default", "default", Flag),
        ],
    ),
    (
        "HTMLCanvasElement",
        &[
            ("width", "width", Unsigned(300)),
            ("height", "height", Unsigned(150)),
        ],
    ),
    ("HTMLMapElement", &[("name", "name", Text)]),
    (
        "HTMLAreaElement",
        &[
            ("alt", "alt", Text),
            ("coords", "coords", Text),
            ("shape", "shape", Text),
            ("target", "target", Text),
            ("download", "download", Text),
            ("ping", "ping", Text),
            ("rel", "rel", Text),
            (
                "referrerPolicy",
                "referrerpolicy",
                Keyword(&REFERRER_POLICY),
            ),
            ("hreflang", "hreflang", Text),
            ("type", "type", Text),
            ("href", "href", Url),
            ("noHref", "nohref", Flag),
        ],
    ),
    (
        "HTMLFormElement",
        &[
            ("acceptCharset", "accept-charset", Text),
            ("action", "action", Url),
            ("autocomplete", "autocomplete", Keyword(&AUTOCOMPLETE)),
            ("enctype", "enctype", Keyword(&ENCTYPE)),
            ("encoding", "enctype", Keyword(&ENCTYPE)),
            ("method", "method", Keyword(&METHOD)),
            ("name", "name", Text),
            ("noValidate", "novalidate", Flag),
            ("target", "target", Text),
        ],
    ),
    (
        "HTMLFieldSetElement",
        &[("disabled", "disabled", Flag), ("name", "name", Text)],
    ),
    ("HTMLLegendElement", &[("align", "align", Text)]),
    ("HTMLLabelElement", &[("htmlFor", "for", Text)]),
    (
        "HTMLInputElement",
        &[
            ("accept", "accept", Text),
            ("alpha", "alpha", Flag),
            ("alt", "alt", Text),
            ("colorSpace", "colorspace", Keyword(&COLOR_SPACE)),
            ("defaultChecked", "checked", Flag),
            ("dirName", "dirname", Text),
            ("disabled", "disabled", Flag),
            ("formAction", "formaction", Url),
            ("formEnctype", "formenctype", Keyword(&FORM_ENCTYPE)),
            ("formMethod", "formmethod", Keyword(&FORM_METHOD)),
            ("formNoValidate", "formnovalidate", Flag),
            ("formTarget", "formtarget", Text),
            ("height", "height", Unsigned(0)),
            ("max", "max", Text),
            ("maxLength", "maxlength", NonNegative(-1)),
            ("min", "min", Text),
            ("minLength", "minlength", NonNegative(-1)),
            ("multiple", "multiple", Flag),
            ("name", "name", Text),
            ("pattern", "pattern", Text),
            ("placeholder", "placeholder", Text),
            ("readOnly", "readonly", Flag),
            ("required", "required", Flag),
            ("size", "size", Positive(20)),
            ("src", "src", Url),
            ("step", "step", Text),
            ("switch", "switch", Flag),
            ("type", "type", Keyword(&INPUT_TYPE)),
            ("width", "width", Unsigned(0)),
            ("defaultValue", "value", Text),
            ("align", "align", Text),
            ("useMap", "usemap", Text),
            ("spellcheck", "spellcheck", Flag),
        ],
    ),
    (
        "HTMLButtonElement",
        &[
            ("disabled", "disabled", Flag),
            ("formAction", "formaction", Url),
            ("formEnctype", "formenctype", Keyword(&FORM_ENCTYPE)),
            ("formMethod", "formmethod", Keyword(&FORM_METHOD)),
            ("formNoValidate", "formnovalidate", Flag),
            ("formTarget", "formtarget", Text),
            ("name", "name", Text),
            ("type", "type", Keyword(&BUTTON_TYPE)),
            ("value", "value", Text),
        ],
    ),
    (
        "HTMLSelectElement",
        &[
            ("disabled", "disabled", Flag),
            ("multiple", "multiple", Flag),
            ("name", "name", Text),
            ("required", "required", Flag),
            ("size", "size", Unsigned(0)),
        ],
    ),
    (
        "HTMLOptGroupElement",
        &[("disabled", "disabled", Flag), ("label", "label", Text)],
    ),
    (
        "HTMLOptionElement",
        &[
            ("disabled", "disabled", Flag),
            ("label", "label", Text),
            ("defaultSelected", "selected", Flag),
            ("value", "value", Text),
        ],
    ),
    (
        "HTMLTextAreaElement",
        &[
            ("cols", "cols", PositiveOrDefault(20)),
            ("dirName", "dirname", Text),
            ("disabled", "disabled", Flag),
            ("maxLength", "maxlength", NonNegative(-1)),
            ("minLength", "minlength", NonNegative(-1)),
            ("name", "name", Text),
            ("placeholder", "placeholder", Text),
            ("readOnly", "readonly", Flag),
            ("required", "required", Flag),
            ("rows", "rows", PositiveOrDefault(2)),
            ("wrap", "wrap", Text),
            ("spellcheck", "spellcheck", Flag),
        ],
    ),
    ("HTMLOutputElement", &[("name", "name", Text)]),
    (
        "HTMLProgressElement",
        &[("max", "max", PositiveDouble(1.0))],
    ),
    (
        "HTMLMeterElement",
        &[
            ("value", "value", Double(0.0)),
            ("min", "min", Double(0.0)),
            ("max", "max", Double(0.0)),
            ("low", "low", Double(0.0)),
            ("high", "high", Double(0.0)),
            ("optimum", "optimum", Double(0.0)),
        ],
    ),
    ("HTMLParagraphElement", &[("align", "align", Text)]),
    (
        "HTMLHRElement",
        &[
            ("align", "align", Text),
            ("color", "color", Text),
            ("noShade", "noshade", Flag),
            ("size", "size", Text),
            ("width", "width", Text),
        ],
    ),
    ("HTMLPreElement", &[("width", "width", Long(0))]),
    ("HTMLQuoteElement", &[("cite", "cite", Url)]),
    (
        "HTMLOListElement",
        &[
            ("reversed", "reversed", Flag),
            ("start", "start", Long(1)),
            ("type", "type", Text),
            ("compact", "compact", Flag),
        ],
    ),
    (
        "HTMLUListElement",
        &[("compact", "compact", Flag), ("type", "type", Text)],
    ),
    (
        "HTMLLIElement",
        &[("value", "value", Long(0)), ("type", "type", Text)],
    ),
    ("HTMLDListElement", &[("compact", "compact", Flag)]),
    ("HTMLDivElement", &[("align", "align", Text)]),
    (
        "HTMLBaseElement",
        &[("href", "href", Url), ("target", "target", Text)],
    ),
    (
        "HTMLLinkElement",
        &[
            ("href", "href", Url),
            ("crossOrigin", "crossorigin", Keyword(&CROSS_ORIGIN)),
            ("rel", "rel", Text),
            ("as", "as", Keyword(&DESTINATION)),
            ("media", "media", Text),
            ("disabled", "disabled", Flag),
            ("integrity", "integrity", Text),
            ("hreflang", "hreflang", Text),
            ("type", "type", Text),
            (
                "referrerPolicy",
                "referrerpolicy",
                Keyword(&REFERRER_POLICY),
            ),
            ("charset", "charset", Text),
            ("rev", "rev", Text),
            ("target", "target", Text),
        ],
    ),
    (
        "HTMLMetaElement",
        &[
            ("name", "name", Text),
            ("httpEquiv", "http-equiv", Text),
            ("content", "content", Text),
            ("media", "media", Text),
            ("scheme", "scheme", Text),
        ],
    ),
    (
        "HTMLStyleElement",
        &[
            ("media", "media", Text),
            ("type", "type", Text),
            ("disabled", "disabled", Flag),
        ],
    ),
    ("HTMLHtmlElement", &[("version", "version", Text)]),
    (
        "HTMLScriptElement",
        &[
            ("src", "src", Url),
            ("type", "type", Text),
            ("noModule", "nomodule", Flag),
            ("charset", "charset", Text),
            ("defer", "defer", Flag),
            ("crossOrigin", "crossorigin", Keyword(&CROSS_ORIGIN)),
            ("integrity", "integrity", Text),
            ("event", "event", Text),
            ("htmlFor", "for", Text),
            ("async", "async", Flag),
            (
                "referrerPolicy",
                "referrerpolicy",
                Keyword(&REFERRER_POLICY),
            ),
        ],
    ),
    ("HTMLSlotElement", &[("name", "name", Text)]),
    (
        "HTMLModElement",
        &[("cite", "cite", Url), ("dateTime", "datetime", Text)],
    ),
    ("HTMLDetailsElement", &[("open", "open", Flag)]),
    ("HTMLMenuElement", &[("compact", "compact", Flag)]),
    ("HTMLDialogElement", &[("open", "open", Flag)]),
    (
        "HTMLMarqueeElement",
        &[
            ("behavior", "behavior", Keyword(&MARQUEE_BEHAVIOR)),
            ("bgColor", "bgcolor", Text),
            ("direction", "direction", Keyword(&MARQUEE_DIRECTION)),
            ("height", "height", Text),
            ("hspace", "hspace", Unsigned(0)),
            ("scrollAmount", "scrollamount", Unsigned(6)),
            ("scrollDelay", "scrolldelay", Unsigned(85)),
            ("trueSpeed", "truespeed", Flag),
            ("vspace", "vspace", Unsigned(0)),
            ("width", "width", Text),
        ],
    ),
    (
        "HTMLFrameSetElement",
        &[("cols", "cols", Text), ("rows", "rows", Text)],
    ),
    (
        "HTMLFrameElement",
        &[
            ("name", "name", Text),
            ("scrolling", "scrolling", Text),
            ("src", "src", Url),
            ("frameBorder", "frameborder", Text),
            ("longDesc", "longdesc", Url),
            ("noResize", "noresize", Flag),
            ("marginHeight", "marginheight", TextOrEmpty),
            ("marginWidth", "marginwidth", TextOrEmpty),
        ],
    ),
    ("HTMLDirectoryElement", &[("compact", "compact", Flag)]),
    (
        "HTMLFontElement",
        &[
            ("color", "color", TextOrEmpty),
            ("face", "face", Text),
            ("size", "size", Text),
        ],
    ),
    (
        "HTMLBodyElement",
        &[
            ("text", "text", TextOrEmpty),
            ("link", "link", TextOrEmpty),
            ("vLink", "vlink", TextOrEmpty),
            ("aLink", "alink", TextOrEmpty),
            ("bgColor", "bgcolor", TextOrEmpty),
            ("background", "background", Text),
        ],
    ),
    ("HTMLHeadingElement", &[("align", "align", Text)]),
    (
        "HTMLTableElement",
        &[
            ("align", "align", Text),
            ("border", "border", Text),
            ("frame", "frame", Text),
            ("rules", "rules", Text),
            ("summary", "summary", Text),
            ("width", "width", Text),
            ("bgColor", "bgcolor", TextOrEmpty),
            ("cellPadding", "cellpadding", TextOrEmpty),
            ("cellSpacing", "cellspacing", TextOrEmpty),
        ],
    ),
    ("HTMLTableCaptionElement", &[("align", "align", Text)]),
    (
        "HTMLTableColElement",
        &[
            (
                "span",
                "span",
                Clamped {
                    default: 1,
                    min: 1,
                    max: 1000,
                },
            ),
            ("align", "align", Text),
            ("ch", "char", Text),
            ("chOff", "charoff", Text),
            ("vAlign", "valign", Text),
            ("width", "width", Text),
        ],
    ),
    (
        "HTMLTableSectionElement",
        &[
            ("align", "align", Text),
            ("ch", "char", Text),
            ("chOff", "charoff", Text),
            ("vAlign", "valign", Text),
        ],
    ),
    (
        "HTMLTableRowElement",
        &[
            ("align", "align", Text),
            ("ch", "char", Text),
            ("chOff", "charoff", Text),
            ("vAlign", "valign", Text),
            ("bgColor", "bgcolor", TextOrEmpty),
        ],
    ),
    (
        "HTMLTableCellElement",
        &[
            (
                "colSpan",
                "colspan",
                Clamped {
                    default: 1,
                    min: 1,
                    max: 1000,
                },
            ),
            (
                "rowSpan",
                "rowspan",
                Clamped {
                    default: 1,
                    min: 0,
                    max: 65534,
                },
            ),
            ("headers", "headers", Text),
            ("scope", "scope", Keyword(&CELL_SCOPE)),
            ("abbr", "abbr", Text),
            ("align", "align", Text),
            ("axis", "axis", Text),
            ("height", "height", Text),
            ("width", "width", Text),
            ("ch", "char", Text),
            ("chOff", "charoff", Text),
            ("noWrap", "nowrap", Flag),
            ("vAlign", "valign", Text),
            ("bgColor", "bgcolor", TextOrEmpty),
        ],
    ),
    (
        "HTMLAnchorElement",
        &[
            ("target", "target", Text),
            ("download", "download", Text),
            ("ping", "ping", Text),
            ("rel", "rel", Text),
            ("hreflang", "hreflang", Text),
            ("type", "type", Text),
            (
                "referrerPolicy",
                "referrerpolicy",
                Keyword(&REFERRER_POLICY),
            ),
            ("href", "href", Url),
            ("coords", "coords", Text),
            ("charset", "charset", Text),
            ("name", "name", Text),
            ("rev", "rev", Text),
            ("shape", "shape", Text),
        ],
    ),
    ("HTMLDataElement", &[("value", "value", Text)]),
    ("HTMLTimeElement", &[("dateTime", "datetime", Text)]),
    ("HTMLBRElement", &[("clear", "clear", Text)]),
];

const DIR: Enumerated = Enumerated {
    keywords: &["ltr", "rtl", "auto"],
    aliases: &[],
    missing: Some(""),
    invalid: Some(""),
};

const CROSS_ORIGIN: Enumerated = Enumerated {
    keywords: &["anonymous", "use-credentials"],
    aliases: &[("", "anonymous")],
    missing: None,
    invalid: Some("anonymous"),
};

const PRELOAD: Enumerated = Enumerated {
    keywords: &["none", "metadata", "auto"],
    aliases: &[("", "auto")],
    missing: Some("metadata"),
    invalid: Some("metadata"),
};

const LOADING: Enumerated = Enumerated {
    keywords: &["lazy", "eager"],
    aliases: &[],
    missing: Some("eager"),
    invalid: Some("eager"),
};

const REFERRER_POLICY: Enumerated = Enumerated {
    keywords: &[
        "",
        "no-referrer",
        "no-referrer-when-downgrade",
        "same-origin",
        "origin",
        "strict-origin",
        "origin-when-cross-origin",
        "strict-origin-when-cross-origin",
        "unsafe-url",
    ],
    aliases: &[],
    missing: Some(""),
    invalid: Some(""),
};

const DECODING: Enumerated = Enumerated {
    keywords: &["async", "sync", "auto"],
    aliases: &[],
    missing: Some("auto"),
    invalid: Some("auto"),
};

const TRACK_KIND: Enumerated = Enumerated {
    keywords: &[
        "subtitles",
        "captions",
        "descriptions",
        "chapters",
        "metadata",
    ],
    aliases: &[],
    missing: Some("subtitles"),
    invalid: Some("metadata"),
};

const AUTOCOMPLETE: Enumerated = Enumerated {
    keywords: &["on", "off"],
    aliases: &[],
    missing: Some("on"),
    invalid: Some("on"),
};

const ENCTYPE: Enumerated = Enumerated {
    keywords: &[
        "application/x-www-form-urlencoded",
        "multipart/form-data",
        "text/plain",
    ],
    aliases: &[],
    missing: Some("application/x-www-form-urlencoded"),
    invalid: Some("application/x-www-form-urlencoded"),
};

const METHOD: Enumerated = Enumerated {
    keywords: &["get", "post", "dialog"],
    aliases: &[],
    missing: Some("get"),
    invalid: Some("get"),
};

const FORM_ENCTYPE: Enumerated = Enumerated {
    keywords: &[
        "application/x-www-form-urlencoded",
        "multipart/form-data",
        "text/plain",
    ],
    aliases: &[],
    missing: Some(""),
    invalid: Some("application/x-www-form-urlencoded"),
};

const COLOR_SPACE: Enumerated = Enumerated {
    keywords: &["limited-srgb", "display-p3"],
    aliases: &[],
    missing: Some("limited-srgb"),
    invalid: Some("limited-srgb"),
};

const FORM_METHOD: Enumerated = Enumerated {
    keywords: &["get", "post", "dialog"],
    aliases: &[],
    missing: Some(""),
    invalid: Some("get"),
};

const INPUT_TYPE: Enumerated = Enumerated {
    keywords: &[
        "hidden",
        "text",
        "search",
        "tel",
        "url",
        "email",
        "password",
        "date",
        "month",
        "week",
        "time",
        "datetime-local",
        "number",
        "range",
        "color",
        "checkbox",
        "radio",
        "file",
        "submit",
        "image",
        "reset",
        "button",
    ],
    aliases: &[],
    missing: Some("text"),
    invalid: Some("text"),
};

const BUTTON_TYPE: Enumerated = Enumerated {
    keywords: &["submit", "reset", "button"],
    aliases: &[],
    missing: Some("submit"),
    invalid: Some("submit"),
};

const DESTINATION: Enumerated = Enumerated {
    keywords: &[
        "fetch",
        "audio",
        "document",
        "embed",
        "font",
        "image",
        "manifest",
        "object",
        "report",
        "script",
        "sharedworker",
        "style",
        "track",
        "video",
        "worker",
        "xslt",
    ],
    aliases: &[],
    missing: Some(""),
    invalid: Some(""),
};

const ENTER_KEY_HINT: Enumerated = Enumerated {
    keywords: &["enter", "done", "go", "next", "previous", "search", "send"],
    aliases: &[],
    missing: Some(""),
    invalid: Some(""),
};

const INPUT_MODE: Enumerated = Enumerated {
    keywords: &[
        "none", "text", "tel", "url", "email", "numeric", "decimal", "search",
    ],
    aliases: &[],
    missing: Some(""),
    invalid: Some(""),
};

const MARQUEE_BEHAVIOR: Enumerated = Enumerated {
    keywords: &["scroll", "slide", "alternate"],
    aliases: &[],
    missing: Some("scroll"),
    invalid: Some("scroll"),
};

const MARQUEE_DIRECTION: Enumerated = Enumerated {
    keywords: &["up", "right", "down", "left"],
    aliases: &[],
    missing: Some("left"),
    invalid: Some("left"),
};

const CELL_SCOPE: Enumerated = Enumerated {
    keywords: &["row", "col", "rowgroup", "colgroup"],
    aliases: &[],
    missing: Some(""),
    invalid: Some(""),
};

const POPOVER: Enumerated = Enumerated {
    keywords: &["auto", "manual", "hint"],
    aliases: &[("", "auto")],
    missing: None,
    invalid: Some("manual"),
};
