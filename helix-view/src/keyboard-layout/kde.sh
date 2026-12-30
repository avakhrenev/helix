case "$1" in
    get)
        reply=$(busctl --user call org.kde.keyboard /Layouts org.kde.KeyboardLayouts getLayout) || exit 1
        printf '%s\n' "${reply#* }"
        ;;
    set)
        exec busctl --user call org.kde.keyboard /Layouts org.kde.KeyboardLayouts setLayout u "$2"
        ;;
    normal)
        busctl --user --json=short call org.kde.keyboard /Layouts org.kde.KeyboardLayouts getLayoutsList |
            jq -r '.data[0] | to_entries | map(select(.value[0] == "us")) | .[0].key // empty'
        ;;
esac
