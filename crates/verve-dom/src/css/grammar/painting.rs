//! The grammars of what is painted and scrolled: images and gradients, shapes, masks, motion
//! paths, scroll snapping, generated content and the alignment shorthands. The second half of
//! [`super::productions`], which has the sizes, the text and the grids.

/// The productions the grammars below name.
pub(super) const PRODUCTIONS: &[(&str, &str)] = &[
    // CSS Images 4 §3: gradients. `in <space>` and the shape or line come in either order.
    (
        "gradient",
        "linear-gradient( <linear-gradient> ) | repeating-linear-gradient( <linear-gradient> ) \
         | radial-gradient( <radial-gradient> ) | repeating-radial-gradient( <radial-gradient> ) \
         | conic-gradient( <conic-gradient> ) | repeating-conic-gradient( <conic-gradient> )",
    ),
    (
        "color-interpolation",
        "in [ srgb | srgb-linear | display-p3 | a98-rgb | prophoto-rgb | rec2020 | lab | oklab \
         | xyz | xyz-d50 | xyz-d65 \
         | [ hsl | hwb | lch | oklch ] [ [ shorter | longer | increasing | decreasing ] hue ]? ]",
    ),
    (
        "linear-gradient",
        "[ [ <angle> | <zero> | to [ [ left | right ] || [ top | bottom ] ] ] || <color-interpolation> ] , <color-stops> \
         | <color-stops>",
    ),
    (
        "radial-gradient",
        "[ <radial-shape> || <color-interpolation> ] , <color-stops> | <color-stops>",
    ),
    (
        "radial-shape",
        "[ <radial-size> [ at <position> ]? ] | at <position>",
    ),
    (
        "radial-size",
        "circle && <length [0,∞]> | ellipse && <length-percentage [0,∞]>{2} \
         | [ circle | ellipse ] || <radial-extent> \
         | <length [0,∞]> | <length-percentage [0,∞]>{2}",
    ),
    (
        "radial-extent",
        "closest-side | closest-corner | farthest-side | farthest-corner",
    ),
    (
        "conic-gradient",
        "[ [ [ from [ <angle> | <zero> ] ]? [ at <position> ]? ]! || <color-interpolation> ] , <angular-stops> \
         | <angular-stops>",
    ),
    (
        "color-stops",
        "<color> <length-percentage>{0,2} \
         [ , [ <length-percentage> , ]? <color> <length-percentage>{0,2} ]*",
    ),
    (
        "angular-stops",
        "<color> <angular-place>{0,2} [ , [ <angular-place> , ]? <color> <angular-place>{0,2} ]*",
    ),
    ("angular-place", "<angle-percentage> | <zero>"),
    ("mask-reference", "none | <image> | <url>"),
    // CSS Shapes 1 §3 and 2 §3.
    (
        "basic-shape",
        "<rectangle-shape> \
         | circle( <shape-radius>? [ at <position> ]? ) \
         | ellipse( <shape-radius>{0,2} [ at <position> ]? ) \
         | polygon( [ <fill-rule> , ]? [ <length-percentage>{2} ]# ) \
         | path( [ <fill-rule> , ]? <svg-path> ) \
         | shape( <fill-rule>? from <position> , <shape-command># )",
    ),
    (
        "rectangle-shape",
        "inset( <length-percentage>{1,4} [ round <'border-radius'> ]? ) \
         | xywh( <length-percentage>{2} <length-percentage [0,∞]>{2} [ round <'border-radius'> ]? ) \
         | rect( [ <length-percentage> | auto ]{4} [ round <'border-radius'> ]? )",
    ),
    ("fill-rule", "nonzero | evenodd"),
    (
        "shape-radius",
        "<length-percentage [0,∞]> | <radial-extent>",
    ),
    ("coordinate-pair", "<length-percentage>{2}"),
    (
        "shape-command",
        "[ move | line ] [ to <position> | by <coordinate-pair> ] \
         | hline [ to [ <length-percentage> | left | center | right | x-start | x-end ] | by <length-percentage> ] \
         | vline [ to [ <length-percentage> | top | center | bottom | y-start | y-end ] | by <length-percentage> ] \
         | curve [ to <position> with <to-control> [ / <to-control> ]? \
           | by <coordinate-pair> with <by-control> [ / <by-control> ]? ] \
         | smooth [ to <position> [ with <to-control> ]? | by <coordinate-pair> [ with <by-control> ]? ] \
         | arc [ to <position> | by <coordinate-pair> ] \
           [ of <length-percentage>{1,2} && [ cw | ccw ]? && [ large | small ]? && [ rotate <angle> ]? ] \
         | close",
    ),
    ("to-control", "<position> | <by-control>"),
    (
        "by-control",
        "<coordinate-pair> [ from [ start | end | origin ] ]?",
    ),
    ("visual-box", "border-box | padding-box | content-box"),
    (
        "coord-box",
        "border-box | padding-box | content-box | fill-box | stroke-box | view-box",
    ),
    ("geometry-box", "<coord-box> | margin-box"),
    (
        "ray",
        "ray( <angle> && [ <radial-extent> | sides ]? && contain? && [ at <position> ]? )",
    ),
    (
        "mask-layer",
        "<mask-reference> || [ <bg-position> [ / <bg-size> ]? ] || <repeat-style> || <coord-box> \
         || [ <coord-box> | no-clip ] || <compositing-operator> || <masking-mode>",
    ),
    (
        "compositing-operator",
        "add | subtract | intersect | exclude",
    ),
    ("masking-mode", "alpha | luminance | match-source"),
    (
        "bg-layer",
        "[ none | <image> ] || [ <bg-position> [ / <bg-size> ]? ] || <repeat-style> \
         || [ scroll | fixed | local ] || <visual-box> || [ <visual-box> | text ]",
    ),
    (
        "final-bg-layer",
        "[ none | <image> ] || [ <bg-position> [ / <bg-size> ]? ] || <repeat-style> \
         || [ scroll | fixed | local ] || <visual-box> || [ <visual-box> | text ] || <color>",
    ),
    (
        "cursor-image",
        "[ <url> | image-set( <any-value> ) | -webkit-image-set( <any-value> ) \
         | light-dark( <any-value> ) ] [ <number>{2} ]?",
    ),
    (
        "cursor-keyword",
        "auto | default | none | context-menu | help | pointer | progress | wait | cell | crosshair \
         | text | vertical-text | alias | copy | move | no-drop | not-allowed | e-resize | n-resize \
         | ne-resize | nw-resize | s-resize | se-resize | sw-resize | w-resize | ew-resize | ns-resize \
         | nesw-resize | nwse-resize | col-resize | row-resize | all-scroll | zoom-in | zoom-out \
         | grab | grabbing | -webkit-grab | -webkit-grabbing | -webkit-zoom-in | -webkit-zoom-out",
    ),
    // CSS Content 3 §2 and CSS Lists 3 §4.
    (
        "counter-function",
        "counter( <counter-name> [ , <counter-style> ]? ) \
         | counters( <counter-name> , <string> [ , <counter-style> ]? )",
    ),
    ("counter-style", "<counter-name> | symbols( <any-value> )"),
    ("scroll-axis", "block | inline | x | y"),
    (
        "timeline-source",
        "auto | none | <dashed-ident> | scroll( [ [ nearest | root | self ] || <scroll-axis> ]? ) \
         | view( [ <scroll-axis> || [ auto | <length-percentage> ]{1,2} ]? )",
    ),
    (
        "text-edge",
        "text [ text | alphabetic ]? | [ cap | ex ] [ text | alphabetic ]",
    ),
];

/// The grammars of the properties checked.
pub(super) const PROPERTIES: &[(&str, &str)] = &[
    // Backgrounds, borders' images and masks.
    (
        "background-position-x",
        "[ center | <x-edge> <length-percentage>? | <length-percentage> ]#",
    ),
    (
        "background-position-y",
        "[ center | <y-edge> <length-percentage>? | <length-percentage> ]#",
    ),
    ("background", "[ <bg-layer> , ]* <final-bg-layer>"),
    ("border-image-source", "none | <image>"),
    (
        "border-image-slice",
        "<number-percentage [0,∞]>{1,4} && fill?",
    ),
    (
        "border-image-width",
        "[ <length-percentage [0,∞]> | <number [0,∞]> | auto ]{1,4}",
    ),
    (
        "border-image-outset",
        "[ <length [0,∞]> | <number [0,∞]> ]{1,4}",
    ),
    (
        "border-image-repeat",
        "[ stretch | repeat | round | space ]{1,2}",
    ),
    (
        "border-image",
        "<'border-image-source'> \
         || <'border-image-slice'> [ / <'border-image-width'> [ / <'border-image-outset'> ]? \
            | / / <'border-image-outset'> ]? \
         || <'border-image-repeat'>",
    ),
    ("mask-image", "<mask-reference>#"),
    ("mask-position", "<position>#"),
    ("mask-repeat", "<repeat-style>#"),
    ("mask-size", "<bg-size>#"),
    (
        "mask-origin",
        "[ <coord-box> | border | padding | content ]#",
    ),
    (
        "mask-clip",
        "[ <coord-box> | no-clip | border | padding | content | text ]#",
    ),
    ("mask-composite", "<compositing-operator>#"),
    (
        "-webkit-mask-composite",
        "[ <compositing-operator> | clear | copy | source-over | source-in | source-out | source-atop \
         | destination-over | destination-in | destination-out | destination-atop | xor | plus-lighter ]#",
    ),
    ("mask-mode", "<masking-mode>#"),
    ("mask-type", "luminance | alpha"),
    ("mask", "<mask-layer>#"),
    // Shapes and motion.
    (
        "clip-path",
        "none | <url> | <basic-shape> || <geometry-box>",
    ),
    (
        "clip",
        "auto | rect( [ <length> | auto ] , [ <length> | auto ] , [ <length> | auto ] , [ <length> | auto ] ) \
         | rect( [ <length> | auto ]{4} )",
    ),
    ("clip-rule", "nonzero | evenodd"),
    ("fill-rule", "nonzero | evenodd"),
    ("stroke-linecap", "butt | round | square"),
    ("stroke-linejoin", "miter | round | bevel"),
    ("stroke-miterlimit", "<number [0,∞]>"),
    ("text-anchor", "start | middle | end"),
    ("marker-start", "none | <url>"),
    ("marker-mid", "none | <url>"),
    ("marker-end", "none | <url>"),
    ("vector-effect", "none | non-scaling-stroke"),
    ("object-view-box", "none | <rectangle-shape>"),
    (
        "shape-outside",
        "none | <image> | <basic-shape> || [ <visual-box> | margin-box ]",
    ),
    (
        "offset-path",
        "none | [ <ray> | <url> | <basic-shape> ] || <coord-box>",
    ),
    ("offset-distance", "<length-percentage>"),
    ("offset-position", "auto | normal | <position>"),
    ("offset-anchor", "auto | <position>"),
    ("offset-rotate", "[ auto | reverse ] || <angle>"),
    (
        "offset",
        "[ <'offset-position'>? [ <'offset-path'> [ <'offset-distance'> || <'offset-rotate'> ]? ]? ]! \
         [ / <'offset-anchor'> ]?",
    ),
    ("color-interpolation", "auto | srgb | linearrgb"),
    ("color-interpolation-filters", "auto | srgb | linearrgb"),
    ("image-orientation", "from-image | none"),
    // Containers, columns and scrolling.
    ("container", "<'container-name'> [ / <'container-type'> ]?"),
    ("columns", "<'column-width'> || <'column-count'>"),
    ("column-rule", "<line-width> || <line-style> || <color>"),
    ("content-visibility", "visible | auto | hidden"),
    ("scroll-margin-top", "<length>"),
    ("scroll-margin-right", "<length>"),
    ("scroll-margin-bottom", "<length>"),
    ("scroll-margin-left", "<length>"),
    ("scroll-margin-block-start", "<length>"),
    ("scroll-margin-block-end", "<length>"),
    ("scroll-margin-inline-start", "<length>"),
    ("scroll-margin-inline-end", "<length>"),
    ("scroll-margin", "<length>{1,4}"),
    ("scroll-margin-block", "<length>{1,2}"),
    ("scroll-margin-inline", "<length>{1,2}"),
    ("scroll-padding-top", "auto | <length-percentage [0,∞]>"),
    ("scroll-padding-right", "<'scroll-padding-top'>"),
    ("scroll-padding-bottom", "<'scroll-padding-top'>"),
    ("scroll-padding-left", "<'scroll-padding-top'>"),
    ("scroll-padding-block-start", "<'scroll-padding-top'>"),
    ("scroll-padding-block-end", "<'scroll-padding-top'>"),
    ("scroll-padding-inline-start", "<'scroll-padding-top'>"),
    ("scroll-padding-inline-end", "<'scroll-padding-top'>"),
    ("scroll-padding", "<'scroll-padding-top'>{1,4}"),
    ("scroll-padding-block", "<'scroll-padding-top'>{1,2}"),
    ("scroll-padding-inline", "<'scroll-padding-top'>{1,2}"),
    (
        "scroll-snap-type",
        "none | [ x | y | block | inline | both ] [ mandatory | proximity ]?",
    ),
    ("scroll-snap-align", "[ none | start | end | center ]{1,2}"),
    ("scroll-snap-stop", "normal | always"),
    ("scroll-initial-target", "none | nearest"),
    (
        "scroll-marker-group",
        "none | [ before | after ] [ tabs | links ]?",
    ),
    ("scroll-target-group", "none | auto"),
    ("scrollbar-color", "auto | <color>{2}"),
    ("scrollbar-gutter", "auto | stable && both-edges?"),
    ("scrollbar-width", "auto | thin | none"),
    ("overflow-clip-margin", "<visual-box> || <length [0,∞]>"),
    ("scroll-timeline-name", "[ none | <dashed-ident> ]#"),
    ("scroll-timeline-axis", "<scroll-axis>#"),
    ("view-timeline-name", "[ none | <dashed-ident> ]#"),
    ("view-timeline-axis", "<scroll-axis>#"),
    (
        "view-timeline-inset",
        "[ [ auto | <length-percentage> ]{1,2} ]#",
    ),
    ("timeline-scope", "none | all | <dashed-ident>#"),
    ("animation-timeline", "<timeline-source>#"),
    // Generated content and lists.
    (
        "content",
        "normal | none | [ <image> | <string> | <counter-function> \
         | open-quote | close-quote | no-open-quote | no-close-quote ]+ \
         [ / [ <string> | <counter-function> ]+ ]?",
    ),
    ("counter-reset", "none | [ <counter-name> <integer>? ]+"),
    ("counter-increment", "none | [ <counter-name> <integer>? ]+"),
    ("counter-set", "none | [ <counter-name> <integer>? ]+"),
    ("quotes", "auto | none | [ <string> <string> ]+"),
    ("list-style-image", "none | <image>"),
    (
        "list-style-type",
        "<custom-ident> | <string> | symbols( <any-value> )",
    ),
    (
        "list-style",
        "<'list-style-position'> || <'list-style-image'> || <'list-style-type'>",
    ),
    // Text decoration and inline layout.
    ("text-decoration-inset", "auto | <length>{1,2}"),
    (
        "text-decoration",
        "<'text-decoration-line'> || <'text-decoration-style'> || <color> || <'text-decoration-thickness'>",
    ),
    ("text-decoration-skip-ink", "auto | none | all"),
    (
        "text-underline-position",
        "auto | [ from-font | under ] || [ left | right ]",
    ),
    (
        "text-emphasis-position",
        "[ over | under ] && [ left | right ]?",
    ),
    (
        "text-emphasis-style",
        "none | <string> | [ filled | open ] || [ dot | circle | double-circle | triangle | sesame ]",
    ),
    ("text-emphasis", "<'text-emphasis-style'> || <color>"),
    ("text-combine-upright", "none | all"),
    ("text-box-trim", "none | trim-start | trim-end | trim-both"),
    ("text-box-edge", "auto | <text-edge>"),
    (
        "text-box",
        "normal | <'text-box-trim'> || <'text-box-edge'>",
    ),
    (
        "initial-letter",
        "normal | <number [1,∞]> [ <integer [1,∞]> | drop | raise ]? | [ drop | raise ] <number [1,∞]>",
    ),
    (
        "alignment-baseline",
        "auto | baseline | alphabetic | ideographic | middle | central | mathematical | hanging \
         | before-edge | text-before-edge | after-edge | text-after-edge | text-top | text-bottom",
    ),
    (
        "dominant-baseline",
        "auto | alphabetic | ideographic | middle | central | mathematical | hanging | use-script \
         | no-change | reset-size | text-after-edge | text-before-edge | text-top | text-bottom",
    ),
    (
        "baseline-shift",
        "baseline | sub | super | <length-percentage>",
    ),
    ("baseline-source", "auto | first | last"),
    // Alignment shorthands (CSS Box Alignment 3 §5.4, §6.3 and §6.4).
    ("place-content", "<'align-content'> <'justify-content'>?"),
    ("place-items", "<'align-items'> <'justify-items'>?"),
    ("place-self", "<'align-self'> <'justify-self'>?"),
    ("grid-row-gap", "<'row-gap'>"),
    ("grid-column-gap", "<'column-gap'>"),
    ("grid-gap", "<'gap'>"),
    // User interface.
    ("cursor", "[ <cursor-image> , ]* <cursor-keyword>"),
    (
        "appearance",
        "none | auto | button | checkbox | listbox | menulist | menulist-button | meter | progress-bar \
         | radio | searchfield | textarea | textfield",
    ),
    ("-webkit-appearance", "<'appearance'>"),
    ("caret-animation", "auto | manual"),
    ("field-sizing", "fixed | content"),
    ("interactivity", "auto | inert"),
    ("will-change", "auto | <change-hint>#"),
    ("forced-color-adjust", "auto | none | preserve-parent-color"),
    ("print-color-adjust", "economy | exact"),
    ("-webkit-line-clamp", "none | <integer [1,∞]>"),
    ("box-decoration-break", "slice | clone"),
    (
        "break-before",
        "auto | avoid | always | avoid-column | avoid-page | column | left | page | recto | right | verso",
    ),
    ("break-after", "<'break-before'>"),
    ("break-inside", "auto | avoid | avoid-column | avoid-page"),
    ("orphans", "<integer [1,∞]>"),
    ("widows", "<integer [1,∞]>"),
];
