//! The grammars themselves: the productions the property grammars name, and the grammar of
//! each property checked, as the specifications give them.

/// The productions the property grammars name, as the specifications give them.
pub(super) const PRODUCTIONS: &[(&str, &str)] = &[
    ("line-width", "<length [0,∞]> | thin | medium | thick"),
    (
        "line-style",
        "none | hidden | dotted | dashed | solid | double | groove | ridge | inset | outset",
    ),
    (
        "outline-line-style",
        "none | dotted | dashed | solid | double | groove | ridge | inset | outset",
    ),
    (
        "position",
        "[ <x-edge> | center | <y-edge> | <length-percentage> ] \
         | [ <x-edge> | center ] && [ <y-edge> | center ] \
         | [ <x-edge> | center | <length-percentage> ] [ <y-edge> | center | <length-percentage> ] \
         | [ <x-edge> <length-percentage> ] && [ <y-edge> <length-percentage> ]",
    ),
    ("x-edge", "left | right | x-start | x-end"),
    ("y-edge", "top | bottom | y-start | y-end"),
    (
        "bg-position-edges",
        "[ center | <x-edge> <length-percentage>? ] && [ center | <y-edge> <length-percentage>? ]",
    ),
    (
        "bg-position",
        "[ <x-edge> | center | <y-edge> | <length-percentage> ] \
         | [ <x-edge> | center | <length-percentage> ] [ <y-edge> | center | <length-percentage> ] \
         | <bg-position-edges>",
    ),
    (
        "size-keyword",
        "min-content | max-content | fit-content | stretch | -webkit-fill-available \
         | -webkit-min-content | -webkit-max-content | -webkit-fit-content | -moz-available \
         | stretch( <length-percentage [0,∞]> )",
    ),
    (
        "easing-function",
        "linear | ease | ease-in | ease-out | ease-in-out | step-start | step-end \
         | cubic-bezier( <number [0,1]> , <number> , <number [0,1]> , <number> ) \
         | steps( <integer [1,∞]> [ , <step-position> ]? ) | steps( <integer [2,∞]> , jump-none ) \
         | linear( [ <number> && <percentage>{0,2} ]# )",
    ),
    (
        "step-position",
        "jump-start | jump-end | jump-both | start | end",
    ),
    ("single-transition-property", "all | <property-ident>"),
    ("transition-behavior-value", "normal | allow-discrete"),
    (
        "single-transition",
        "[ none | <single-transition-property> ] || <time> || <easing-function> || <time> || <transition-behavior-value>",
    ),
    (
        "transform-function",
        "matrix( <number>#{6} ) | matrix3d( <number>#{16} ) \
         | translate( <length-percentage> [ , <length-percentage> ]? ) \
         | translatex( <length-percentage> ) | translatey( <length-percentage> ) | translatez( <length> ) \
         | translate3d( <length-percentage> , <length-percentage> , <length> ) \
         | scale( <number-percentage> [ , <number-percentage> ]? ) \
         | scalex( <number-percentage> ) | scaley( <number-percentage> ) | scalez( <number-percentage> ) \
         | scale3d( <number-percentage> , <number-percentage> , <number-percentage> ) \
         | rotate( <angle> | <zero> ) | rotatex( <angle> | <zero> ) | rotatey( <angle> | <zero> ) | rotatez( <angle> | <zero> ) \
         | rotate3d( <number> , <number> , <number> , [ <angle> | <zero> ] ) \
         | skew( [ <angle> | <zero> ] [ , [ <angle> | <zero> ] ]? ) | skewx( <angle> | <zero> ) | skewy( <angle> | <zero> ) \
         | perspective( <length [0,∞]> | none )",
    ),
    (
        "bg-size",
        "[ <length-percentage [0,∞]> | auto ]{1,2} | cover | contain",
    ),
    (
        "repeat-style",
        "repeat-x | repeat-y | [ repeat | space | round | no-repeat ]{1,2}",
    ),
    (
        "shadow",
        "<color>? && [ <length>{2} [ <length [0,∞]> <length>? ]? ] && inset?",
    ),
    (
        "text-shadow-item",
        "<color>? && [ <length>{2} <length [0,∞]>? ]",
    ),
    (
        "grid-line",
        "auto | <grid-ident> | [ <integer> && <grid-ident>? ] | [ span && [ <integer [1,∞]> || <grid-ident> ] ]",
    ),
    (
        "track-breadth",
        "<length-percentage [0,∞]> | <flex [0,∞]> | min-content | max-content | auto",
    ),
    (
        "inflexible-breadth",
        "<length-percentage [0,∞]> | min-content | max-content | auto",
    ),
    ("fixed-breadth", "<length-percentage [0,∞]>"),
    (
        "track-size",
        "<track-breadth> | minmax( <inflexible-breadth> , <track-breadth> ) | fit-content( <length-percentage [0,∞]> )",
    ),
    (
        "fixed-size",
        "<fixed-breadth> | minmax( <fixed-breadth> , <track-breadth> ) | minmax( <inflexible-breadth> , <fixed-breadth> )",
    ),
    (
        "track-repeat",
        "repeat( <integer [1,∞]> , [ <line-names>? <track-size> ]+ <line-names>? )",
    ),
    (
        "auto-repeat",
        "repeat( [ auto-fill | auto-fit ] , [ <line-names>? <auto-repeat-size> ]+ <line-names>? )",
    ),
    // Intrinsic sizes repeat too (the CSSWG's 2024 resolution); a flexible one alone does not.
    (
        "auto-repeat-size",
        "<inflexible-breadth> | minmax( <inflexible-breadth> , <track-breadth> ) \
         | fit-content( <length-percentage [0,∞]> )",
    ),
    (
        "fixed-repeat",
        "repeat( <integer [1,∞]> , [ <line-names>? <fixed-size> ]+ <line-names>? )",
    ),
    (
        "track-list",
        "[ <line-names>? [ <track-size> | <track-repeat> ] ]+ <line-names>?",
    ),
    (
        "auto-track-list",
        "[ <line-names>? [ <fixed-size> | <fixed-repeat> ] ]* <line-names>? <auto-repeat> \
         [ <line-names>? [ <fixed-size> | <fixed-repeat> ] ]* <line-names>?",
    ),
    (
        "name-repeat",
        "repeat( [ <integer [1,∞]> | auto-fill ] , <line-names>+ )",
    ),
    ("line-name-list", "[ <line-names> | <name-repeat> ]+"),
    (
        "explicit-track-list",
        "[ <line-names>? <track-size> ]+ <line-names>?",
    ),
    (
        "content-distribution",
        "space-between | space-around | space-evenly | stretch",
    ),
    ("overflow-position", "unsafe | safe"),
    (
        "content-position",
        "center | start | end | flex-start | flex-end",
    ),
    (
        "self-position",
        "center | start | end | self-start | self-end | flex-start | flex-end",
    ),
    ("baseline-position", "[ first | last ]? baseline"),
    ("display-outside", "block | inline | run-in"),
    (
        "display-inside",
        "flow | flow-root | table | flex | grid | ruby | math | grid-lanes",
    ),
    (
        "display-internal",
        "table-row-group | table-header-group | table-footer-group | table-row | table-cell \
         | table-column-group | table-column | table-caption | ruby-base | ruby-text \
         | ruby-base-container | ruby-text-container",
    ),
    (
        "display-legacy",
        "inline-block | inline-table | inline-flex | inline-grid | inline-grid-lanes | -webkit-box | -webkit-inline-box | -webkit-flex | -webkit-inline-flex",
    ),
    (
        "filter-function",
        "blur( <length [0,∞]>? ) | brightness( <number-percentage [0,∞]>? ) | contrast( <number-percentage [0,∞]>? ) \
         | drop-shadow( <color>? && [ <length>{2} <length [0,∞]>? ] ) | grayscale( <number-percentage [0,∞]>? ) \
         | hue-rotate( [ <angle> | <zero> ]? ) | invert( <number-percentage [0,∞]>? ) \
         | opacity( <number-percentage [0,∞]>? ) | saturate( <number-percentage [0,∞]>? ) \
         | sepia( <number-percentage [0,∞]>? )",
    ),
    (
        "absolute-size",
        "xx-small | x-small | small | medium | large | x-large | xx-large | xxx-large",
    ),
    (
        "font-stretch-keyword",
        "normal | ultra-condensed | extra-condensed | condensed | semi-condensed | semi-expanded | expanded | extra-expanded | ultra-expanded",
    ),
    (
        "timeline-range-name",
        "cover | contain | entry | exit | entry-crossing | exit-crossing | scroll",
    ),
    (
        "animation-range-item",
        "normal | <length-percentage> | <timeline-range-name> <length-percentage>?",
    ),
    (
        "single-animation",
        "<time [0,∞]> || <easing-function> || <time> || [ infinite | <number [0,∞]> ] \
         || [ normal | reverse | alternate | alternate-reverse ] || [ none | forwards | backwards | both ] \
         || [ running | paused ] || [ none | <custom-ident> | <string> ]",
    ),
    ("intrinsic-size", "auto? [ none | <length [0,∞]> ]"),
    ("font-variant-css2", "normal | small-caps"),
    (
        "system-family-name",
        "caption | icon | menu | message-box | small-caption | status-bar",
    ),
    (
        "spacing-trim",
        "space-all | normal | space-first | trim-start | trim-both | trim-all",
    ),
];

/// The grammars of the properties checked, as the specifications give them (with the
/// prefixed and legacy keywords browsers still take).
pub(super) const PROPERTIES: &[(&str, &str)] = &[
    // Box sizes.
    (
        "width",
        "auto | <length-percentage [0,∞]> | <size-keyword> | fit-content( <length-percentage [0,∞]> )",
    ),
    (
        "height",
        "auto | <length-percentage [0,∞]> | <size-keyword> | fit-content( <length-percentage [0,∞]> )",
    ),
    (
        "min-width",
        "auto | <length-percentage [0,∞]> | <size-keyword> | fit-content( <length-percentage [0,∞]> )",
    ),
    (
        "min-height",
        "auto | <length-percentage [0,∞]> | <size-keyword> | fit-content( <length-percentage [0,∞]> )",
    ),
    (
        "max-width",
        "none | <length-percentage [0,∞]> | <size-keyword> | fit-content( <length-percentage [0,∞]> )",
    ),
    (
        "max-height",
        "none | <length-percentage [0,∞]> | <size-keyword> | fit-content( <length-percentage [0,∞]> )",
    ),
    ("inline-size", "<'width'>"),
    ("block-size", "<'width'>"),
    ("min-inline-size", "<'min-width'>"),
    ("min-block-size", "<'min-width'>"),
    ("max-inline-size", "<'max-width'>"),
    ("max-block-size", "<'max-width'>"),
    ("box-sizing", "content-box | border-box"),
    (
        "aspect-ratio",
        "auto || [ <number [0,∞]> [ / <number [0,∞]> ]? ]",
    ),
    // Margins, padding and insets.
    ("margin-top", "<length-percentage> | auto"),
    ("margin-right", "<length-percentage> | auto"),
    ("margin-bottom", "<length-percentage> | auto"),
    ("margin-left", "<length-percentage> | auto"),
    ("margin-block-start", "<length-percentage> | auto"),
    ("margin-block-end", "<length-percentage> | auto"),
    ("margin-inline-start", "<length-percentage> | auto"),
    ("margin-inline-end", "<length-percentage> | auto"),
    ("margin", "<'margin-top'>{1,4}"),
    ("margin-block", "<'margin-top'>{1,2}"),
    ("margin-inline", "<'margin-top'>{1,2}"),
    ("padding-top", "<length-percentage [0,∞]>"),
    ("padding-right", "<length-percentage [0,∞]>"),
    ("padding-bottom", "<length-percentage [0,∞]>"),
    ("padding-left", "<length-percentage [0,∞]>"),
    ("padding-block-start", "<length-percentage [0,∞]>"),
    ("padding-block-end", "<length-percentage [0,∞]>"),
    ("padding-inline-start", "<length-percentage [0,∞]>"),
    ("padding-inline-end", "<length-percentage [0,∞]>"),
    ("padding", "<'padding-top'>{1,4}"),
    ("padding-block", "<'padding-top'>{1,2}"),
    ("padding-inline", "<'padding-top'>{1,2}"),
    ("top", "auto | <length-percentage>"),
    ("right", "auto | <length-percentage>"),
    ("bottom", "auto | <length-percentage>"),
    ("left", "auto | <length-percentage>"),
    ("inset-block-start", "auto | <length-percentage>"),
    ("inset-block-end", "auto | <length-percentage>"),
    ("inset-inline-start", "auto | <length-percentage>"),
    ("inset-inline-end", "auto | <length-percentage>"),
    ("inset", "<'top'>{1,4}"),
    ("inset-block", "<'top'>{1,2}"),
    ("inset-inline", "<'top'>{1,2}"),
    // Borders and outlines.
    ("border-top-width", "<line-width>"),
    ("border-right-width", "<line-width>"),
    ("border-bottom-width", "<line-width>"),
    ("border-left-width", "<line-width>"),
    ("border-block-start-width", "<line-width>"),
    ("border-block-end-width", "<line-width>"),
    ("border-inline-start-width", "<line-width>"),
    ("border-inline-end-width", "<line-width>"),
    ("border-width", "<line-width>{1,4}"),
    ("border-block-width", "<line-width>{1,2}"),
    ("border-inline-width", "<line-width>{1,2}"),
    ("border-top-style", "<line-style>"),
    ("border-right-style", "<line-style>"),
    ("border-bottom-style", "<line-style>"),
    ("border-left-style", "<line-style>"),
    ("border-block-start-style", "<line-style>"),
    ("border-block-end-style", "<line-style>"),
    ("border-inline-start-style", "<line-style>"),
    ("border-inline-end-style", "<line-style>"),
    ("border-style", "<line-style>{1,4}"),
    ("border-block-style", "<line-style>{1,2}"),
    ("border-inline-style", "<line-style>{1,2}"),
    ("border-color", "<color>{1,4}"),
    ("border-block-color", "<color>{1,2}"),
    ("border-inline-color", "<color>{1,2}"),
    ("border-top", "<line-width> || <line-style> || <color>"),
    ("border-right", "<line-width> || <line-style> || <color>"),
    ("border-bottom", "<line-width> || <line-style> || <color>"),
    ("border-left", "<line-width> || <line-style> || <color>"),
    (
        "border-block-start",
        "<line-width> || <line-style> || <color>",
    ),
    (
        "border-block-end",
        "<line-width> || <line-style> || <color>",
    ),
    (
        "border-inline-start",
        "<line-width> || <line-style> || <color>",
    ),
    (
        "border-inline-end",
        "<line-width> || <line-style> || <color>",
    ),
    ("border-block", "<line-width> || <line-style> || <color>"),
    ("border-inline", "<line-width> || <line-style> || <color>"),
    ("border", "<line-width> || <line-style> || <color>"),
    ("border-top-left-radius", "<length-percentage [0,∞]>{1,2}"),
    ("border-top-right-radius", "<length-percentage [0,∞]>{1,2}"),
    (
        "border-bottom-right-radius",
        "<length-percentage [0,∞]>{1,2}",
    ),
    (
        "border-bottom-left-radius",
        "<length-percentage [0,∞]>{1,2}",
    ),
    (
        "border-start-start-radius",
        "<length-percentage [0,∞]>{1,2}",
    ),
    ("border-start-end-radius", "<length-percentage [0,∞]>{1,2}"),
    ("border-end-start-radius", "<length-percentage [0,∞]>{1,2}"),
    ("border-end-end-radius", "<length-percentage [0,∞]>{1,2}"),
    (
        "border-radius",
        "<length-percentage [0,∞]>{1,4} [ / <length-percentage [0,∞]>{1,4} ]?",
    ),
    ("outline-width", "<line-width>"),
    ("outline-style", "auto | <outline-line-style>"),
    ("outline-offset", "<length>"),
    (
        "outline",
        "<'outline-color'> || <'outline-style'> || <'outline-width'>",
    ),
    ("outline-color", "auto | <color>"),
    ("border-collapse", "separate | collapse"),
    ("border-spacing", "<length [0,∞]>{1,2}"),
    // Display and positioning.
    (
        "display",
        "[ <display-outside> || <display-inside> ] \
         | <display-outside>? && [ flow | flow-root ]? && list-item \
         | <display-internal> | contents | none | <display-legacy>",
    ),
    (
        "position",
        "static | relative | absolute | sticky | fixed | -webkit-sticky",
    ),
    ("float", "left | right | none | inline-start | inline-end"),
    (
        "clear",
        "none | left | right | both | inline-start | inline-end",
    ),
    ("visibility", "visible | hidden | collapse"),
    ("z-index", "auto | <integer>"),
    (
        "overflow-x",
        "visible | hidden | clip | scroll | auto | overlay",
    ),
    (
        "overflow-y",
        "visible | hidden | clip | scroll | auto | overlay",
    ),
    (
        "overflow-block",
        "visible | hidden | clip | scroll | auto | overlay",
    ),
    (
        "overflow-inline",
        "visible | hidden | clip | scroll | auto | overlay",
    ),
    (
        "overflow",
        "[ visible | hidden | clip | scroll | auto | overlay ]{1,2}",
    ),
    ("object-fit", "fill | contain | cover | none | scale-down"),
    ("object-position", "<position>"),
    ("isolation", "auto | isolate"),
    ("table-layout", "auto | fixed"),
    ("caption-side", "top | bottom"),
    ("empty-cells", "show | hide"),
    // Flexbox, grid and alignment.
    (
        "flex-direction",
        "row | row-reverse | column | column-reverse",
    ),
    (
        "flex-wrap",
        "nowrap | [ [ wrap | wrap-reverse ] || balance ]",
    ),
    ("flex-flow", "<'flex-direction'> || <'flex-wrap'>"),
    ("flex-grow", "<number [0,∞]>"),
    ("flex-shrink", "<number [0,∞]>"),
    ("flex-basis", "content | <'width'>"),
    (
        "flex",
        "none | [ <'flex-grow'> <'flex-shrink'>? || <'flex-basis'> ]",
    ),
    ("order", "<integer>"),
    (
        "justify-content",
        "normal | <content-distribution> | <overflow-position>? [ <content-position> | left | right ]",
    ),
    (
        "align-content",
        "normal | <baseline-position> | <content-distribution> | <overflow-position>? <content-position>",
    ),
    (
        "align-items",
        "normal | stretch | <baseline-position> | <overflow-position>? <self-position> | anchor-center",
    ),
    (
        "align-self",
        "auto | normal | stretch | <baseline-position> | <overflow-position>? <self-position> | anchor-center",
    ),
    (
        "justify-items",
        "normal | stretch | <baseline-position> | <overflow-position>? [ <self-position> | left | right ] \
         | legacy | legacy && [ left | right | center ] | anchor-center",
    ),
    (
        "justify-self",
        "auto | normal | stretch | <baseline-position> | <overflow-position>? [ <self-position> | left | right ] | anchor-center",
    ),
    ("row-gap", "normal | <length-percentage [0,∞]>"),
    ("column-gap", "normal | <length-percentage [0,∞]>"),
    ("gap", "<'row-gap'> <'column-gap'>?"),
    ("grid-row-start", "<grid-line>"),
    ("grid-row-end", "<grid-line>"),
    ("grid-column-start", "<grid-line>"),
    ("grid-column-end", "<grid-line>"),
    ("grid-row", "<grid-line> [ / <grid-line> ]?"),
    ("grid-column", "<grid-line> [ / <grid-line> ]?"),
    ("grid-area", "<grid-line> [ / <grid-line> ]{0,3}"),
    ("grid-auto-flow", "[ row | column ] || dense"),
    ("grid-auto-rows", "<track-size>+"),
    ("grid-auto-columns", "<track-size>+"),
    (
        "grid-template-columns",
        "none | <track-list> | <auto-track-list> | subgrid <line-name-list>? | masonry",
    ),
    (
        "grid-template-rows",
        "none | <track-list> | <auto-track-list> | subgrid <line-name-list>? | masonry",
    ),
    // Transforms.
    ("transform", "none | <transform-function>+"),
    (
        "translate",
        "none | <length-percentage> [ <length-percentage> <length>? ]?",
    ),
    (
        "rotate",
        "none | <angle> | [ x | y | z | <number>{3} ] && <angle>",
    ),
    ("scale", "none | <number-percentage>{1,3}"),
    (
        "transform-origin",
        "[ left | center | right | top | bottom | <length-percentage> ] \
         | [ left | center | right | <length-percentage> ] [ top | center | bottom | <length-percentage> ] <length>? \
         | [ [ center | left | right ] && [ center | top | bottom ] ] <length>?",
    ),
    ("transform-style", "flat | preserve-3d"),
    (
        "transform-box",
        "content-box | border-box | fill-box | stroke-box | view-box",
    ),
    ("perspective", "none | <length [0,∞]>"),
    ("perspective-origin", "<position>"),
    ("backface-visibility", "visible | hidden"),
    // Transitions and animations.
    (
        "transition-property",
        "none | <single-transition-property>#",
    ),
    ("transition-duration", "<time [0,∞]>#"),
    ("transition-delay", "<time>#"),
    ("transition-timing-function", "<easing-function>#"),
    ("transition-behavior", "<transition-behavior-value>#"),
    ("transition", "<single-transition>#"),
    ("animation-duration", "[ auto | <time [0,∞]> ]#"),
    ("animation-delay", "<time>#"),
    ("animation-timing-function", "<easing-function>#"),
    (
        "animation-iteration-count",
        "[ infinite | <number [0,∞]> ]#",
    ),
    (
        "animation-direction",
        "[ normal | reverse | alternate | alternate-reverse ]#",
    ),
    (
        "animation-fill-mode",
        "[ none | forwards | backwards | both ]#",
    ),
    ("animation-play-state", "[ running | paused ]#"),
    ("animation-composition", "[ replace | add | accumulate ]#"),
    ("animation-name", "[ none | <custom-ident> | <string> ]#"),
    // Backgrounds and shadows.
    ("background-image", "[ none | <image> ]#"),
    ("background-repeat", "<repeat-style>#"),
    ("background-attachment", "[ scroll | fixed | local ]#"),
    ("background-position", "<bg-position>#"),
    ("background-size", "<bg-size>#"),
    (
        "background-clip",
        "[ border-box | padding-box | content-box | text | border-area ]#",
    ),
    (
        "background-origin",
        "[ border-box | padding-box | content-box ]#",
    ),
    ("box-shadow", "none | <shadow>#"),
    ("text-shadow", "none | <text-shadow-item>#"),
    // Text and fonts.
    (
        "font-weight",
        "normal | bold | bolder | lighter | <number [1,1000]>",
    ),
    (
        "font-style",
        "normal | italic | oblique <angle [-90deg,90deg]>?",
    ),
    (
        "font-size",
        "<absolute-size> | larger | smaller | <length-percentage [0,∞]> | math | -webkit-xxx-large",
    ),
    // One word is no CSS-wide keyword nor `default`; in a name of several, any word is.
    (
        "font-family",
        "[ <string> | <custom-ident> | <ident> <ident>+ ]#",
    ),
    (
        "font-size-adjust",
        "none | [ ex-height | cap-height | ch-width | ic-width | ic-height ]? [ from-font | <number [0,∞]> ]",
    ),
    (
        "font-stretch",
        "<font-stretch-keyword> | <percentage [0,∞]>",
    ),
    ("font-width", "<font-stretch-keyword> | <percentage [0,∞]>"),
    (
        "font-feature-settings",
        "normal | [ <opentype-tag> [ <integer [0,∞]> | on | off ]? ]#",
    ),
    (
        "font-variation-settings",
        "normal | [ <opentype-tag> <number> ]#",
    ),
    ("font-kerning", "auto | normal | none"),
    ("font-optical-sizing", "auto | none"),
    (
        "line-height",
        "normal | <number [0,∞]> | <length-percentage [0,∞]>",
    ),
    ("letter-spacing", "normal | <length-percentage>"),
    ("word-spacing", "normal | <length-percentage>"),
    (
        "text-transform",
        "none | [ capitalize | uppercase | lowercase ] || full-width || full-size-kana | math-auto",
    ),
    (
        "text-align",
        "start | end | left | right | center | justify | match-parent | justify-all \
         | -webkit-auto | -webkit-left | -webkit-right | -webkit-center | -webkit-match-parent",
    ),
    (
        "text-align-last",
        "auto | start | end | left | right | center | justify | match-parent",
    ),
    (
        "white-space",
        "normal | pre | pre-wrap | pre-line | nowrap | break-spaces \
         | <'white-space-collapse'> || <'text-wrap-mode'> || <'white-space-trim'>",
    ),
    (
        "white-space-trim",
        "none | [ discard-before || discard-after || discard-inner ]",
    ),
    (
        "white-space-collapse",
        "collapse | discard | preserve | preserve-breaks | preserve-spaces | break-spaces",
    ),
    ("text-wrap-mode", "wrap | nowrap"),
    (
        "text-wrap-style",
        "auto | balance | stable | pretty | avoid-orphans",
    ),
    ("text-wrap", "<'text-wrap-mode'> || <'text-wrap-style'>"),
    (
        "word-break",
        "normal | keep-all | break-all | break-word | auto-phrase | manual",
    ),
    ("overflow-wrap", "normal | break-word | anywhere"),
    ("word-wrap", "normal | break-word | anywhere"),
    ("hyphens", "none | manual | auto"),
    ("text-overflow", "[ clip | ellipsis | <string> ]{1,2}"),
    (
        "text-indent",
        "<length-percentage> && hanging? && each-line?",
    ),
    (
        "vertical-align",
        "baseline | sub | super | text-top | text-bottom | middle | top | bottom \
         | -webkit-baseline-middle | <length-percentage>",
    ),
    (
        "text-decoration-line",
        "none | [ underline || overline || line-through || blink ] | spelling-error | grammar-error",
    ),
    (
        "text-decoration-style",
        "solid | double | dotted | dashed | wavy",
    ),
    (
        "text-decoration-thickness",
        "auto | from-font | <length-percentage>",
    ),
    ("text-underline-offset", "auto | <length-percentage>"),
    ("direction", "ltr | rtl"),
    (
        "unicode-bidi",
        "normal | embed | isolate | bidi-override | isolate-override | plaintext",
    ),
    (
        "writing-mode",
        "horizontal-tb | vertical-rl | vertical-lr | sideways-rl | sideways-lr | lr | lr-tb | rl | rl-tb | tb | tb-rl",
    ),
    (
        "text-orientation",
        "mixed | upright | sideways | sideways-right",
    ),
    ("tab-size", "<number [0,∞]> | <length [0,∞]>"),
    ("list-style-position", "inside | outside"),
    // Columns, containment and the rest.
    ("column-count", "auto | <integer [1,∞]>"),
    ("column-width", "auto | <length [0,∞]>"),
    ("column-rule-width", "<line-width>"),
    ("column-rule-style", "<line-style>"),
    ("column-span", "none | all | <integer [1,∞]>"),
    ("column-fill", "auto | balance | balance-all"),
    (
        "contain",
        "none | strict | content | [ [ size | inline-size ] || layout || style || paint ]",
    ),
    (
        "container-type",
        "normal | [ [ size | inline-size ] || scroll-state ]",
    ),
    ("container-name", "none | <container-ident>+"),
    ("scroll-behavior", "auto | smooth"),
    ("overscroll-behavior-x", "contain | none | auto"),
    ("overscroll-behavior-y", "contain | none | auto"),
    ("overscroll-behavior-block", "contain | none | auto"),
    ("overscroll-behavior-inline", "contain | none | auto"),
    ("overscroll-behavior", "[ contain | none | auto ]{1,2}"),
    (
        "touch-action",
        "auto | none | [ [ pan-x | pan-left | pan-right ] || [ pan-y | pan-up | pan-down ] || pinch-zoom ] | manipulation",
    ),
    ("user-select", "auto | text | none | contain | all"),
    (
        "resize",
        "none | both | horizontal | vertical | block | inline",
    ),
    (
        "pointer-events",
        "auto | none | visiblepainted | visiblefill | visiblestroke | visible | painted | fill | stroke | all | bounding-box",
    ),
    (
        "background-blend-mode",
        "[ normal | multiply | screen | overlay | darken | lighten | color-dodge | color-burn \
         | hard-light | soft-light | difference | exclusion | hue | saturation | color | luminosity ]#",
    ),
    (
        "mix-blend-mode",
        "normal | multiply | screen | overlay | darken | lighten | color-dodge | color-burn \
         | hard-light | soft-light | difference | exclusion | hue | saturation | color | luminosity \
         | plus-darker | plus-lighter",
    ),
    (
        "image-rendering",
        "auto | smooth | high-quality | pixelated | crisp-edges | -webkit-optimize-contrast",
    ),
    ("filter", "none | [ <filter-function> | <url> ]+"),
    ("backdrop-filter", "none | [ <filter-function> | <url> ]+"),
    // Grid shorthands.
    ("grid-template-areas", "none | <string>+"),
    (
        "grid-template",
        "none | [ <'grid-template-rows'> / <'grid-template-columns'> ] \
         | [ <line-names>? <string> <track-size>? <line-names>? ]+ [ / <explicit-track-list> ]?",
    ),
    (
        "grid",
        "<'grid-template'> \
         | <'grid-template-rows'> / [ auto-flow && dense? ] <'grid-auto-columns'>? \
         | [ auto-flow && dense? ] <'grid-auto-rows'>? / <'grid-template-columns'>",
    ),
    // Animations along a timeline, and the animation shorthand.
    ("animation-range-start", "<animation-range-item>#"),
    ("animation-range-end", "<animation-range-item>#"),
    (
        "animation-range",
        "[ <animation-range-item> <animation-range-item>? ]#",
    ),
    ("animation", "<single-animation>#"),
    // Fonts.
    (
        "font",
        "[ [ <'font-style'> || <font-variant-css2> || <'font-weight'> || <font-stretch-keyword> ]? \
         <'font-size'> [ / <'line-height'> ]? <'font-family'> ] | <system-family-name>",
    ),
    (
        "font-variant-ligatures",
        "normal | none | [ [ common-ligatures | no-common-ligatures ] \
         || [ discretionary-ligatures | no-discretionary-ligatures ] \
         || [ historical-ligatures | no-historical-ligatures ] || [ contextual | no-contextual ] ]",
    ),
    (
        "font-variant-caps",
        "normal | small-caps | all-small-caps | petite-caps | all-petite-caps | unicase | titling-caps",
    ),
    (
        "font-variant-numeric",
        "normal | [ [ lining-nums | oldstyle-nums ] || [ proportional-nums | tabular-nums ] \
         || [ diagonal-fractions | stacked-fractions ] || ordinal || slashed-zero ]",
    ),
    (
        "font-variant-east-asian",
        "normal | [ [ jis78 | jis83 | jis90 | jis04 | simplified | traditional ] \
         || [ full-width | proportional-width ] || ruby ]",
    ),
    ("font-variant-position", "normal | sub | super"),
    ("font-variant-emoji", "normal | text | emoji | unicode"),
    (
        "font-variant-alternates",
        "normal | [ stylistic( <custom-ident> ) || historical-forms || styleset( <custom-ident># ) \
         || character-variant( <custom-ident># ) || swash( <custom-ident> ) \
         || ornaments( <custom-ident> ) || annotation( <custom-ident> ) ]",
    ),
    (
        "font-variant",
        "normal | none | [ [ common-ligatures | no-common-ligatures ] \
         || [ discretionary-ligatures | no-discretionary-ligatures ] \
         || [ historical-ligatures | no-historical-ligatures ] || [ contextual | no-contextual ] \
         || [ small-caps | all-small-caps | petite-caps | all-petite-caps | unicase | titling-caps ] \
         || stylistic( <custom-ident> ) || historical-forms || styleset( <custom-ident># ) \
         || character-variant( <custom-ident># ) || swash( <custom-ident> ) \
         || ornaments( <custom-ident> ) || annotation( <custom-ident> ) \
         || [ lining-nums | oldstyle-nums ] || [ proportional-nums | tabular-nums ] \
         || [ diagonal-fractions | stacked-fractions ] || ordinal || slashed-zero \
         || [ jis78 | jis83 | jis90 | jis04 | simplified | traditional ] \
         || [ full-width | proportional-width ] || ruby || [ sub | super ] \
         || [ text | emoji | unicode ] ]",
    ),
    (
        "font-synthesis",
        "none | [ weight || [ style | oblique-only ] || small-caps || position ]",
    ),
    ("font-synthesis-weight", "auto | none"),
    ("font-synthesis-style", "auto | none | oblique-only"),
    ("font-synthesis-small-caps", "auto | none"),
    ("font-synthesis-position", "auto | none"),
    ("font-language-override", "normal | <string>"),
    (
        "font-palette",
        "normal | light | dark | <dashed-ident> | palette-mix( <any-value> )",
    ),
    // Text.
    (
        "hanging-punctuation",
        "none | [ first || [ force-end | allow-end ] || last ]",
    ),
    ("line-break", "auto | loose | normal | strict | anywhere"),
    ("wrap-inside", "auto | avoid"),
    (
        "text-group-align",
        "none | start | end | left | right | center",
    ),
    (
        "text-justify",
        "auto | none | inter-word | inter-character | distribute",
    ),
    ("hyphenate-character", "auto | <string>"),
    ("hyphenate-limit-chars", "[ auto | <integer [1,∞]> ]{1,3}"),
    ("hyphenate-limit-lines", "no-limit | <integer [0,∞]>"),
    (
        "text-autospace",
        "normal | auto | no-autospace \
         | [ ideograph-alpha || ideograph-numeric || punctuation ] || [ insert | replace ]",
    ),
    ("text-spacing-trim", "<spacing-trim> | auto"),
    (
        "text-spacing",
        "normal | none | auto | <'text-autospace'> || <'text-spacing-trim'>",
    ),
    ("view-transition-name", "none | <custom-ident>"),
    (
        "margin-trim",
        "none | [ block || inline ] | [ block-start || inline-start || block-end || inline-end ]",
    ),
    // Sizes kept for content that is not there.
    ("contain-intrinsic-width", "<intrinsic-size>"),
    ("contain-intrinsic-height", "<intrinsic-size>"),
    ("contain-intrinsic-block-size", "<intrinsic-size>"),
    ("contain-intrinsic-inline-size", "<intrinsic-size>"),
    ("contain-intrinsic-size", "<intrinsic-size>{1,2}"),
    ("interpolate-size", "numeric-only | allow-keywords"),
    ("overlay", "none | auto"),
];
