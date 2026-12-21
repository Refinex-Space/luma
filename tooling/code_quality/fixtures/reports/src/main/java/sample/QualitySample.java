package sample;

/**
 * Gives source and bytecode analyzers the same intentional string identity comparison.
 *
 * @author refinex
 */
public final class QualitySample {
    /**
     * Creates a stateless comparison target that can be reused across input values.
     */
    public QualitySample() {
    }

    /**
     * Compares references so all three analyzers can report the same expression.
     *
     * @param status value to compare, possibly null
     * @return true only for the literal's own reference
     */
    public boolean isReady(String status) {
        return status == "ready";
    }
}
