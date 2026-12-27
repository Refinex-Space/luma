export function OrderTotal({ cents }: { cents: number }) {
    return (cents / 100).toFixed(2);
}
